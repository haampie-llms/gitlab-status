//! Renders in-memory state into static HTML/text files and pre-compressed `.gz`
//! copies for nginx's `gzip_static`. Only dirty refs are regenerated, and files
//! are rewritten only when their content changes so ETags stay stable.

use crate::state::{pr_ref, Active, Generate, Job, Pipeline, Queued, Running, State, Usual, MAX_RUNNING};
use crate::{log, time, Config, Shared};
use flate2::{write::GzEncoder, Compression};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// Maximum number of earlier pipelines shown on one branch page.
const MAX_PER_PAGE: usize = 40;

pub struct Site {
    root: PathBuf,
    /// Content hash of every file written, by path relative to `root`.
    hashes: HashMap<String, u64>,
    /// Files generated for each ref, to delete them when the ref expires.
    by_ref: HashMap<String, Vec<String>>,
    /// When the overview was last rendered; its sections depend on the clock.
    index_at: i64,
    first_pass: bool,
    /// Log excerpt directory (ignored by `sweep`).
    excerpts: PathBuf,
    /// Per-ref hash of "also fails in" cross-references, used to trigger
    /// re-rendering when failures on other refs change.
    elsewhere: HashMap<String, u64>,
}

impl Site {
    pub fn new(root: PathBuf) -> Self {
        Site {
            root,
            hashes: HashMap::new(),
            by_ref: HashMap::new(),
            index_at: 0,
            first_pass: true,
            excerpts: PathBuf::new(),
            elsewhere: HashMap::new(),
        }
    }

    fn put(&mut self, rel: &str, body: &str) {
        let mut h = DefaultHasher::new();
        body.hash(&mut h);
        let hash = h.finish();
        if self.hashes.get(rel) == Some(&hash) {
            return;
        }
        match write(&self.root.join(rel), body) {
            Ok(()) => {
                self.hashes.insert(rel.to_string(), hash);
            }
            Err(e) => log(&format!("cannot write {rel}: {e}")),
        }
    }

    fn del(&mut self, rel: &str) {
        self.hashes.remove(rel);
        let path = self.root.join(rel);
        let _ = std::fs::remove_file(with_suffix(&path, ".gz"));
        let _ = std::fs::remove_file(path);
    }

    /// Removes stale generated pages left over from previous runs under the
    /// repository directory.
    fn sweep(&mut self, repo: &str) {
        fn walk(site: &Site, dir: &Path, removed: &mut usize) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    // Log excerpts are managed by `gitlab::sweep_excerpts`.
                    Ok(t) if t.is_dir() && path == site.excerpts => {}
                    Ok(t) if t.is_dir() => {
                        walk(site, &path, removed);
                        let _ = std::fs::remove_dir(&path); // only succeeds when empty
                    }
                    Ok(t) if t.is_file() => {
                        let rel = path.strip_prefix(&site.root).ok().and_then(|p| p.to_str());
                        let known = rel.map_or(false, |rel| {
                            site.hashes.contains_key(rel.strip_suffix(".gz").unwrap_or(rel))
                        });
                        if !known && std::fs::remove_file(&path).is_ok() {
                            *removed += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut removed = 0;
        self.excerpts = self.root.join(repo).join(EXCERPT_DIR);
        walk(self, &self.root.join(repo), &mut removed);
        if removed > 0 {
            log(&format!("removed {removed} stale files from a previous run"));
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Atomically writes a site file and its pre-compressed `.gz` copy,
/// creating parent directories as needed.
pub fn write(path: &Path, body: &str) -> std::io::Result<()> {
    let mut gz = GzEncoder::new(Vec::with_capacity(body.len() / 4 + 64), Compression::new(6));
    gz.write_all(body.as_bytes())?;
    let gz = gz.finish()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    replace(path, body.as_bytes())?;
    replace(&with_suffix(path, ".gz"), &gz)
}

/// Subdirectory under the repository root storing job log excerpts.
pub const EXCERPT_DIR: &str = "job";

/// Relative site path (without leading slash) for a job's log excerpt.
pub fn excerpt_path(cfg: &Config, job: u64) -> String {
    format!("{}/{EXCERPT_DIR}/{job}.txt", cfg.github_repo)
}

fn replace(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Site path (without `.html`) of the page for a ref, GitHub style:
/// `/<repo>/pull/<n>` for mirrored PRs, `/<repo>/tree/<branch>` otherwise.
fn ref_url(cfg: &Config, ref_: &str) -> Option<String> {
    if let Some((n, _)) = pr_ref(ref_) {
        return Some(format!("/{}/pull/{n}", cfg.github_repo));
    }
    // Reject refs that could cause path traversal.
    let safe = !ref_.is_empty()
        && !ref_.contains('\0')
        && ref_.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    safe.then(|| format!("/{}/tree/{ref_}", cfg.github_repo))
}

struct Esc<'a>(&'a str);

impl std::fmt::Display for Esc<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut rest = self.0;
        while let Some(i) = rest.find(['&', '<', '>', '"', '\'']) {
            f.write_str(&rest[..i])?;
            f.write_str(match rest.as_bytes()[i] {
                b'&' => "&amp;",
                b'<' => "&lt;",
                b'>' => "&gt;",
                b'"' => "&quot;",
                _ => "&#39;",
            })?;
            rest = &rest[i + 1..];
        }
        f.write_str(rest)
    }
}

/// Percent-encodes a path for use in an href (slashes are kept).
struct Href<'a>(&'a str);

impl std::fmt::Display for Href<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        for b in self.0.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                f.write_str(std::str::from_utf8(&[b]).unwrap())?;
            } else {
                write!(f, "%{b:02X}")?;
            }
        }
        Ok(())
    }
}

/// `2026-11-30 23:26 UTC`
fn when(t: i64) -> String {
    let iso = time::iso(t);
    format!("{} {} UTC", &iso[..10], &iso[11..16])
}

/// `11-30 23:26`, for table cells (the column header says UTC).
fn when_short(t: i64) -> String {
    let iso = time::iso(t);
    format!("{} {}", &iso[5..10], &iso[11..16])
}

/// How long ago, in one unit: `now`, `12m ago`, `23h ago`, `3d ago`. Rounded
/// down, so anything within the last 24 hours is in hours at most.
fn ago(secs: i64) -> String {
    match secs {
        s if s < 60 => "now".to_string(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

/// As many names as fit in `max` characters, then `+N`.
fn clip_list(names: &[&str], max: usize) -> String {
    let mut out = String::new();
    for (i, name) in names.iter().enumerate() {
        if i > 0 && out.len() + name.len() + 2 > max {
            let _ = write!(out, ", +{}", names.len() - i);
            break;
        }
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(name);
    }
    out
}

fn took(secs: i64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

fn class(status: &str) -> &'static str {
    match status {
        "success" => "success",
        "failed" => "failed",
        "running" => "running",
        _ => "other",
    }
}

fn rank(status: &str) -> u8 {
    match status {
        "failed" => 0,
        "running" => 1,
        "canceling" => 2,
        "pending" => 3,
        "created" => 4,
        "manual" => 6,
        "success" => 7,
        "canceled" => 8,
        "skipped" => 9,
        _ => 5,
    }
}

const STYLE: &str = "\
:root { color-scheme: light dark; --bg: #fff; --fg: #1f2328; --dim: #656d76; --line: #d0d7de;
  --head: #f6f8fa; --hover: #f3f4f6; --link: #0969da; --ok: #1a7f37; --bad: #cf222e; --run: #9a6700; }
@media (prefers-color-scheme: dark) {
  :root { --bg: #0d1117; --fg: #e6edf3; --dim: #8b949e; --line: #30363d;
    --head: #161b22; --hover: #1c2128; --link: #58a6ff; --ok: #3fb950; --bad: #f85149; --run: #d29922; }
}
body { font-family: sans-serif; max-width: 84em; margin: 1em auto; padding: 0 1em;
  background: var(--bg); color: var(--fg); }
a, a:visited { color: var(--link); }
table { border-collapse: collapse; table-layout: fixed; width: 100%; min-width: 50em; }
th, td { border: 1px solid var(--line); padding: 3px 8px; text-align: left;
  white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
th { background: var(--head); position: sticky; top: 0; }
th[scope=row] { position: static; }
table.fit { width: auto; min-width: 0; table-layout: auto; }
p.sub { color: var(--dim); }
tr:hover td { background: var(--hover); }
/* The other columns of the overview have fixed widths that add up to some
   58em. Branch, the only link to the page of a branch without a pull request,
   gets the rest, and keeps at least 16em of it on a narrow screen. */
table.pipes { min-width: 74em; }
col.status { width: 7em; } col.pr { width: 5em; } col.progress { width: 9.5em; }
col.jobs { width: 5.5em; } col.count { width: 7em; }
col.stacks { width: 11em; } col.time { width: 6em; } col.id { width: 6em; }
col.stack { width: 17em; } col.stage { width: 10.5em; } col.reason { width: 17em; }
col.log { width: 8em; } col.also { width: 13em; } col.job { width: 28em; }
footer { margin-top: 3em; padding-top: 0.8em; border-top: 1px solid var(--line);
  color: var(--dim); font-size: small; }
.success { color: var(--ok); }
.failed { color: var(--bad); font-weight: bold; }
.running { color: var(--run); }
.other, .allowed, .allowed a { color: var(--dim); }
.num { text-align: right; font-variant-numeric: tabular-nums; }
.bar { display: inline-block; width: 5em; height: 0.55em; margin-right: 0.5em;
  background: var(--line); border-radius: 0.3em; overflow: hidden; }
.bar > span { display: block; height: 100%; background: var(--run); }
.bar.bad > span { background: var(--bad); }
.bar.prelim { background: repeating-linear-gradient(90deg, var(--line) 0 0.35em, transparent 0.35em 0.6em); }
.bar.prelim + .pct { color: var(--dim); }
.slow { font-weight: bold; text-decoration: none; cursor: help; }
.pct { display: inline-block; width: 2.6em; text-align: right; font-variant-numeric: tabular-nums; }
";

/// Status symbol shown next to the status label (for accessibility beyond color).
fn symbol(status: &str) -> &'static str {
    match status {
        "success" => "✓",
        "failed" => "✗",
        "running" => "●",
        "canceled" | "skipped" => "–",
        _ => "○",
    }
}

/// Writes the HTML document header. `text` is the optional plain-text URL
/// for `<link rel="alternate">`; `status` sets the favicon color.
fn page_start(out: &mut String, title: &str, text: Option<&str>, status: Option<&str>) {
    let color = match status {
        Some("failed") => "cf222e",
        Some("success") => "1a7f37",
        Some("running") => "bf8700",
        _ => "888888",
    };
    let _ = write!(
        out,
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n\
         <meta http-equiv=\"refresh\" content=\"60\">\n\
         <title>{}</title>\n\
         <link rel=\"icon\" href=\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' \
         viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='7' fill='%23{color}'/%3E%3C/svg%3E\">\n",
        Esc(title)
    );
    if let Some(text) = text {
        let _ = write!(out, "<link rel=\"alternate\" type=\"text/plain\" href=\"{}\">\n", Href(text));
    }
    let _ = write!(out, "<style>\n{STYLE}</style>\n</head>\n<body>\n");
}

/// Shared page footer that fetches `/sync.txt` so the last-synced time updates
/// without regenerating every page (falls back to a plain link without JS).
const PAGE_END: &str = "<footer id=\"sync\"><a href=\"/sync.txt\">sync status</a></footer>\n\
<script>fetch(\"/sync.txt\").then(r => r.ok && r.text()).then(t => { \
if (t) document.getElementById(\"sync\").textContent = t })</script>\n\
</body>\n</html>\n";

fn page_end(out: &mut String) {
    out.push_str(PAGE_END);
}

struct Links<'a> {
    cfg: &'a Config,
}

impl Links<'_> {
    fn pipeline(&self, id: u64) -> String {
        format!("{}/{}/-/pipelines/{id}", self.cfg.gitlab_url, self.cfg.project)
    }
    fn job(&self, id: u64) -> String {
        format!("{}/{}/-/jobs/{id}", self.cfg.gitlab_url, self.cfg.project)
    }
    fn github(&self, rest: &str) -> String {
        format!("https://github.com/{}/{rest}", self.cfg.github_repo)
    }
}

/// `2 failed (e4s, radiuss), 1 running, 5 success, 11 skipped` (plain text)
fn stack_summary(p: &Pipeline) -> String {
    let mut groups: BTreeMap<(u8, &str), Vec<&str>> = BTreeMap::new();
    for s in &p.stacks {
        let status = s.effective_status();
        groups.entry((rank(status), status)).or_default().push(&s.name);
    }
    let mut out = String::new();
    for ((_, status), names) in groups {
        if !out.is_empty() {
            out.push_str(", ");
        }
        let _ = write!(out, "{} {status}", names.len());
        if status == "failed" {
            let _ = write!(out, " ({})", names.join(", "));
        }
    }
    out
}

/// The failed jobs of a pipeline with their stack ("" for the parent's own).
fn failed_rows(p: &Pipeline) -> impl Iterator<Item = (&str, &Job)> {
    let children = p.stacks.iter().filter_map(|s| Some((s.name.as_str(), s.child.as_ref()?)));
    p.failed.iter().map(|j| ("", j)).chain(children.flat_map(|(stack, c)| c.failed.iter().map(move |j| (stack, j))))
}

/// Page identity: mirrored branches of a PR share one entry, other branches
/// have their own. Sorts branches first, then PRs newest-first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Origin<'a> {
    Branch(&'a str),
    Pr(std::cmp::Reverse<u64>),
}

fn origin(ref_: &str) -> Origin<'_> {
    match pr_ref(ref_) {
        Some((n, _)) => Origin::Pr(std::cmp::Reverse(n)),
        None => Origin::Branch(ref_),
    }
}

/// Index mapping `(stack, job_name)` to branches/PRs where that job currently
/// fails. Uses each origin's newest pipeline, plus its newest finished
/// pipeline if the newest one is still running.
pub struct Elsewhere<'a>(HashMap<(&'a str, &'a str), BTreeSet<Origin<'a>>>);

impl<'a> Elsewhere<'a> {
    pub fn new(st: &'a State) -> Self {
        let mut map: HashMap<(&str, &str), BTreeSet<Origin>> = HashMap::new();
        // Whether a finished pipeline of the origin has been taken.
        let mut taken: HashMap<Origin, bool> = HashMap::new();
        for p in st.pipelines.values().rev() {
            let (from, done) = (origin(&p.ref_), is_done(&p.status));
            match taken.get(&from) {
                Some(true) => continue,
                Some(false) if !done => continue,
                _ => taken.insert(from, done),
            };
            for (stack, job) in failed_rows(p) {
                map.entry((stack, job.name.as_str())).or_default().insert(from);
            }
        }
        Elsewhere(map)
    }

    /// Other branches and PRs where this job also fails.
    fn others(&self, stack: &str, job: &Job, me: Origin) -> Vec<Origin<'a>> {
        let all = self.0.get(&(stack, job.name.as_str()));
        all.into_iter().flatten().filter(|o| **o != me).copied().collect()
    }

    /// Computes a per-ref hash of cross-referenced failures for change detection.
    fn views(&self, st: &'a State) -> HashMap<String, u64> {
        let mut views: HashMap<&str, DefaultHasher> = HashMap::new();
        for p in st.pipelines.values() {
            for (stack, job) in failed_rows(p) {
                let others = self.others(stack, job, origin(&p.ref_));
                if !others.is_empty() {
                    (job.id, others).hash(views.entry(&p.ref_).or_default());
                }
            }
        }
        views.into_iter().map(|(ref_, h)| (ref_.to_string(), h.finish())).collect()
    }
}

/// `develop, #8009, +2`: at most `max` names, then how many more.
fn also_text(others: &[Origin], max: usize) -> String {
    let mut out = String::new();
    for (i, o) in others.iter().take(max).enumerate() {
        out.push_str(if i > 0 { ", " } else { "" });
        match o {
            Origin::Branch(b) => out.push_str(b),
            Origin::Pr(n) => {
                let _ = write!(out, "#{}", n.0);
            }
        }
    }
    if others.len() > max {
        let _ = write!(out, ", +{}", others.len() - max);
    }
    out
}

/// Formats `others` as comma-separated HTML links, capped at `max` entries.
fn also_html(cfg: &Config, others: &[Origin], max: usize) -> String {
    let mut out = String::new();
    for (i, o) in others.iter().take(max).enumerate() {
        out.push_str(if i > 0 { ", " } else { "" });
        let (url, name) = match o {
            Origin::Branch(b) => (ref_url(cfg, b), b.to_string()),
            Origin::Pr(n) => (Some(format!("/{}/pull/{}", cfg.github_repo, n.0)), format!("#{}", n.0)),
        };
        match url {
            Some(url) => {
                let _ = write!(out, "<a href=\"{}\">{}</a>", Href(&url), Esc(&name));
            }
            None => {
                let _ = write!(out, "{}", Esc(&name));
            }
        }
    }
    if others.len() > max {
        let _ = write!(out, ", +{}", others.len() - max);
    }
    out
}

/// Aggregates `(running, pending, earliest_pending_since)` across a pipeline.
fn active_totals(active: &[(&str, &Active)]) -> (u32, u32, i64) {
    let since = active.iter().map(|(_, a)| a.pending_since).filter(|t| *t > 0).min();
    (
        active.iter().map(|(_, a)| a.running_total).sum(),
        active.iter().map(|(_, a)| a.pending).sum(),
        since.unwrap_or(0),
    )
}

/// Formats active job counts (e.g. `43 jobs running, 7 waiting for a runner
/// (longest: 26m 3s)`), wrapping "waiting for a runner" in `<abbr>` for HTML.
fn busy_phrase(running: u32, pending: u32, wait: i64, html: bool) -> String {
    let mut out = match (running, pending) {
        (0, 0) => return "no job running or waiting for a runner".to_string(),
        (0, _) => "no job running".to_string(),
        (n, _) => format!("{} running", plural(n as usize, "job")),
    };
    if pending > 0 {
        let _ = write!(out, ", {pending} ");
        out.push_str(if html {
            "<abbr title=\"Ready to run, but no runner has picked the job up yet\">waiting for a runner</abbr>"
        } else {
            "waiting for a runner"
        });
        if wait > 0 {
            let _ = write!(out, " (longest: {})", took(wait));
        }
    }
    out
}

/// Active job summary for a single pipeline.
fn active_summary(p: &Pipeline, html: bool) -> String {
    let (running, pending, since) = active_totals(&p.active());
    busy_phrase(running, pending, if since > 0 { (p.active_at - since).max(0) } else { 0 }, html)
}

/// Active job summary summed across all currently running pipelines
/// (including superseded ones). Returns `None` if none have been queried yet.
fn busy_total(st: &State, html: bool) -> Option<String> {
    let (mut running, mut pending, mut wait, mut read) = (0, 0, 0, false);
    for p in st.pipelines.values().filter(|p| !is_done(&p.status) && p.active_at > 0) {
        let (r, w, since) = active_totals(&p.active());
        (running, pending, read) = (running + r, pending + w, true);
        if since > 0 {
            wait = wait.max(p.active_at - since);
        }
    }
    read.then(|| busy_phrase(running, pending, wait, html))
}

/// The longest-running jobs of a pipeline with their stack, longest first.
fn longest_running(p: &Pipeline) -> Vec<(&str, &Running)> {
    let active = p.active();
    let mut jobs: Vec<(&str, &Running)> =
        active.iter().flat_map(|(stack, a)| a.running.iter().map(move |j| (*stack, j))).collect();
    jobs.sort_by_key(|(_, j)| (j.started, j.id));
    jobs.truncate(MAX_RUNNING);
    jobs
}

/// The longest-running jobs of all running pipelines (superseded ones too, as
/// in `busy_total`), longest first. Each pipeline is read at its own time, so
/// a duration is the one its pipeline's page shows.
fn longest_running_all(st: &State, max: usize) -> Vec<(&Pipeline, &str, &Running)> {
    let going = st.pipelines.values().filter(|p| !is_done(&p.status) && p.active_at > 0);
    let mut jobs: Vec<(&Pipeline, &str, &Running)> =
        going.flat_map(|p| longest_running(p).into_iter().map(move |(stack, j)| (p, stack, j))).collect();
    jobs.sort_by_key(|(p, _, j)| (std::cmp::Reverse(p.active_at - j.started), j.id));
    jobs.truncate(max);
    jobs
}

/// The jobs that wait for a runner with one set of tags, in all running pipelines.
struct Queue<'a> {
    tags: &'a str,
    jobs: u32,
    /// How long the job that has waited longest has been waiting (0 if unknown).
    longest: i64,
    /// How long the running jobs with these tags waited: median and number.
    usual: Option<(i64, usize)>,
    /// The waiting jobs with their pipeline and stack, and how long each has
    /// been waiting (0 if unknown), the longest wait first.
    listed: Vec<(&'a Pipeline, &'a str, &'a Queued, i64)>,
}

impl Queue<'_> {
    /// Where the jobs are listed on the page of waiting jobs.
    fn anchor(&self) -> String {
        let plain = |c: char| if c.is_ascii_alphanumeric() || c == '_' || c == '.' { c } else { '-' };
        if self.tags.is_empty() { "none".to_string() } else { self.tags.chars().map(plain).collect() }
    }
}

/// The jobs that wait for a runner in all running pipelines (superseded ones
/// too, as in `busy_total`), by the tags they need a runner to have, the
/// longest wait first. That wait is no place in a queue: GitLab does not hand
/// jobs out in the order they came in. Nor does it say how long a job waits,
/// as the jobs that got a runner quickly are not among the waiting ones; that
/// is what the running jobs are for, the ones that got theirs in the last hour.
/// Each pipeline is read at its own time, as in `longest_running_all`.
/// Also returns how many waiting jobs are not among them, as GitLab lists at
/// most 100 of a stack.
fn waiting_all(st: &State) -> (Vec<Queue<'_>>, u32) {
    let mut by_tags: BTreeMap<&str, Queue> = BTreeMap::new();
    let mut started: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    let mut unknown = 0;
    for p in st.pipelines.values().filter(|p| !is_done(&p.status) && p.active_at > 0) {
        for (stack, active) in p.active() {
            for w in &active.waiting {
                started.entry(&w.tags).or_default().extend(&w.started);
                if w.jobs == 0 {
                    continue;
                }
                let tags = w.tags.as_str();
                let q = by_tags.entry(tags).or_insert(Queue { tags, jobs: 0, longest: 0, usual: None, listed: Vec::new() });
                let wait = |since: i64| if since > 0 { (p.active_at - since).max(0) } else { 0 };
                q.jobs += w.jobs;
                q.longest = q.longest.max(wait(w.since));
                q.listed.extend(w.listed.iter().map(|j| (p, stack, j, wait(j.since))));
            }
            unknown += active.pending.saturating_sub(active.waiting.iter().map(|w| w.jobs).sum());
        }
    }
    let mut rows: Vec<Queue> = by_tags.into_values().collect();
    for q in &mut rows {
        q.usual = median(started.remove(q.tags).unwrap_or_default());
        q.listed.sort_by_key(|(_, _, j, wait)| (std::cmp::Reverse(*wait), j.id));
    }
    rows.sort_by_key(|q| (std::cmp::Reverse(q.longest), std::cmp::Reverse(q.jobs), q.tags));
    (rows, unknown)
}

/// The median of `secs` and how many they are, if any.
fn median(mut secs: Vec<u32>) -> Option<(i64, usize)> {
    secs.sort_unstable();
    let middle = (secs.len().saturating_sub(1) / 2, secs.len() / 2);
    secs.get(middle.1).map(|high| ((secs[middle.0] as i64 + *high as i64) / 2, secs.len()))
}

/// The Stack and Job cells of a row in a table of running or waiting jobs.
fn job_cells(links: &Links, stack: &str, id: u64, name: &str) -> String {
    format!(
        "<td title=\"{stack}\">{stack}</td><td title=\"{name}\"><a href=\"{}\"><code>{}</code></a></td>",
        Esc(&links.job(id)),
        Esc(&short_name(name)),
        stack = Esc(stack),
        name = Esc(name),
    )
}

/// The PR and Branch cells of a row for a job of `p`. A pipeline that is not
/// the newest of its branch has its details on the page of its commit.
fn pipeline_cells(st: &State, cfg: &Config, p: &Pipeline) -> String {
    if superseded(st, p) && is_sha(&p.sha) {
        let url = format!("/{}/commit/{}", cfg.github_repo, p.sha);
        ref_cells(st, &p.ref_, Some(&url), " <span class=\"other\">(earlier pipeline)</span>")
    } else {
        ref_cells(st, &p.ref_, ref_url(cfg, &p.ref_).as_deref(), "")
    }
}

/// The header of the column that `running_for` adds after the running time.
const USUALLY: &str = "<th><abbr title=\"Median run time of earlier runs of this package in the same stack. \
                       A rough estimate, as those runs may be other versions or variants.\">Usually</abbr></th>";

/// The cells that say how long a job had been running at `at`, and how long
/// it usually takes: the median of the earlier runs of its package in its
/// stack, as a rough estimate, and nothing if those are too few. That one is a
/// time of the past next to a current one, so it is dimmed and its header and
/// tooltip say what it is. The running time has a `!` in front if it is
/// clearly longer (`Usual::exceeded`), which is a hint and worded as one: the
/// runs are few, and are not all of the same build.
fn running_for(st: &State, stack: &str, job: &Running, at: i64) -> String {
    let usual = st.usual(stack, &job.name).filter(Usual::enough);
    let mark = usual.filter(|u| u.exceeded(at - job.started)).map(|u| {
        format!(
            "<abbr class=\"slow\" title=\"Running much longer than usual: {} earlier runs of this package in this stack \
             took {} (median). It may be stuck, though those runs can be other versions or variants.\">!</abbr> ",
            u.runs,
            took(u.median)
        )
    });
    let usually = match usual {
        Some(u) => format!(
            "<td class=\"num other\" title=\"Median of {} earlier runs of this package in this stack\">{}</td>",
            u.runs,
            took(u.median)
        ),
        None => "<td class=\"num\"></td>".into(),
    };
    format!(
        "<td class=\"num\" title=\"started {}\">{}{}</td>{usually}",
        when(job.started),
        mark.unwrap_or_default(),
        took((at - job.started).max(0))
    )
}

/// The same in plain text, to go after the running time of the job: how long
/// it usually takes in parentheses, led by a `!` if the job runs clearly longer.
fn usual_text(st: &State, stack: &str, job: &Running, at: i64) -> String {
    let Some(u) = st.usual(stack, &job.name).filter(Usual::enough) else { return String::new() };
    let mark = if u.exceeded(at - job.started) { "!, " } else { "" };
    format!(" ({mark}usually {})", took(u.median))
}

/// Whether the page of the pipeline's branch or PR leads with a newer pipeline.
fn superseded(st: &State, p: &Pipeline) -> bool {
    st.pipelines.range(p.id + 1..).any(|(_, q)| origin(&q.ref_) == origin(&p.ref_))
}

/// The PR and Branch cells of a row on the overview, linked to `url`. `note`
/// is HTML that goes after the branch.
fn ref_cells(st: &State, ref_: &str, url: Option<&str>, note: &str) -> String {
    match (url, pr_ref(ref_)) {
        // Link both the PR number and the branch name to the detail page.
        (Some(url), Some((n, _))) => format!(
            "<td class=\"num\"><a href=\"{url}\">#{n}</a></td><td title=\"{branch}\">\
             <a href=\"{url}\"><code>{branch}</code></a>{note}</td>",
            url = Href(url),
            branch = Esc(branch_name(st, ref_))
        ),
        (Some(url), None) => format!(
            "<td class=\"num\"></td><td title=\"{branch}\"><a href=\"{}\"><code>{branch}</code></a>{note}</td>",
            Href(url),
            branch = Esc(ref_)
        ),
        (None, _) => {
            format!("<td class=\"num\"></td><td title=\"{branch}\"><code>{branch}</code>{note}</td>", branch = Esc(ref_))
        }
    }
}

/// Renders one failed-job table row. `excerpt` enables the local excerpt link;
/// `also` renders the optional "Also fails in" column.
fn job_row(out: &mut String, links: &Links, stack: &str, job: &Job, excerpt: bool, also: Option<&[Origin]>) {
    // Cells that may be cut off carry the full text as a tooltip.
    let _ = write!(
        out,
        "<tr{}><td title=\"{stack}\">{stack}</td><td title=\"{name}\"><a href=\"{url}\"><code>{}</code></a></td>\
         <td>{}</td><td>{}{}</td>",
        if job.allow_failure { " class=\"allowed\"" } else { "" },
        Esc(&short_name(&job.name)),
        Esc(&job.stage),
        Esc(&job.reason),
        if job.allow_failure { " (allowed)" } else { "" },
        stack = Esc(stack),
        name = Esc(&job.name),
        url = Esc(&links.job(job.id)),
    );
    if let Some(others) = also {
        let _ = write!(
            out,
            "<td title=\"{}\">{}</td>",
            Esc(&also_text(others, usize::MAX)),
            also_html(links.cfg, others, 3)
        );
    }
    out.push_str("<td>");
    if excerpt {
        let _ = write!(out, "<a href=\"/{}\">excerpt</a> · ", Href(&excerpt_path(links.cfg, job.id)));
    }
    let _ = write!(out, "<a href=\"{}/raw\">full</a></td></tr>\n", Esc(&links.job(job.id)));
}

fn fact(out: &mut String, name: &str, class: &str, value: &str) {
    let _ = write!(out, "<tr><th scope=\"row\">{name}</th><td");
    if !class.is_empty() {
        let _ = write!(out, " class=\"{class}\"");
    }
    let _ = write!(out, ">{value}</td></tr>\n");
}

/// Renders the body of a PR, branch, or commit page: summary table, failed
/// jobs across all stacks, active jobs (if running), stack statuses, and a
/// table of earlier pipelines. `lead` rows are prepended to the summary table.
fn detail(out: &mut String, st: &State, cfg: &Config, also: &Elsewhere, lead: &[(&str, String)], pipes: &[&Pipeline]) {
    let Some(p) = pipes.first() else { return };
    let links = Links { cfg };
    let short = |sha: &str| sha.get(..10).unwrap_or(sha).to_string();
    let loaded = !(p.bridges_dirty && p.stacks.is_empty());

    // Hard failures first, allowed failures after, each ordered by stack.
    let mut rows: Vec<(&str, &Job)> = failed_rows(p).collect();
    let mut truncated: Vec<&str> = Vec::new();
    if p.truncated {
        truncated.push("the parent pipeline");
    }
    for s in &p.stacks {
        if s.child.as_ref().map_or(false, |c| c.truncated) {
            truncated.push(&s.name);
        }
    }
    rows.sort_by_key(|(_, j)| j.allow_failure);
    let hard = rows.iter().filter(|(_, j)| !j.allow_failure).count();
    let allowed = rows.len() - hard;
    let going = !is_done(&p.status);

    // ---- facts
    out.push_str("<table class=\"fit\">\n");
    for (name, value) in lead {
        fact(out, name, "", value);
    }
    fact(out, "Status", class(&p.status), &format!("{} {}", symbol(&p.status), Esc(&p.status)));
    match p.jobs_progress() {
        Some((done, total)) if going => {
            let value = match p.unstarted() {
                0 => format!(
                    "{} of {} done ({}%)",
                    thousands(done),
                    thousands(total),
                    done as u64 * 100 / total.max(1) as u64
                ),
                n => format!(
                    "{} of {} done so far ({}%); more will come, as {n} of {} stacks {} still being generated",
                    thousands(done),
                    thousands(total),
                    done as u64 * 100 / total.max(1) as u64,
                    p.stacks.len(),
                    if n == 1 { "is" } else { "are" },
                ),
            };
            fact(out, "Jobs", "", &value);
        }
        Some((_, total)) => fact(out, "Jobs", "", &thousands(total)),
        None if going && p.unstarted() > 0 => {
            let value = format!("not known yet, as {} of {} stacks {} still being generated", p.unstarted(),
                p.stacks.len(), if p.unstarted() == 1 { "is" } else { "are" });
            fact(out, "Jobs", "", &value);
        }
        None => {}
    }
    let mut failed = match (loaded, hard) {
        (false, _) => "not loaded yet".to_string(),
        (true, 0) if going => "none so far".to_string(),
        (true, 0) => "none".to_string(),
        // Only real failures are marked; allowed ones are a side note.
        (true, n) => format!("<span class=\"failed\">{n}</span>"),
    };
    if allowed > 0 {
        let _ = write!(failed, ", and {allowed} allowed to fail");
    }
    let loading = p.loading();
    if loaded && !loading.is_empty() {
        let _ = write!(failed, " (still loading: {})", Esc(&loading.join(", ")));
    }
    fact(out, "Failed jobs", "", &failed);
    fact(
        out,
        "Pipeline",
        "",
        &format!("<a href=\"{}\">{}</a>", Esc(&links.pipeline(p.id)), p.id),
    );
    let commit = match &p.head {
        Some(head) => format!(
            "<a href=\"{}\"><code>{}</code></a> (CI merge commit <code>{}</code>)",
            Esc(&links.github(&format!("commit/{head}"))),
            Esc(&short(head)),
            Esc(&short(&p.sha)),
        ),
        None => format!("<code>{}</code>", Esc(&short(&p.sha))),
    };
    fact(out, "Commit", "", &commit);
    fact(out, "Started", "", &when(p.created));
    if going {
        fact(out, "Last change", "", &when(p.updated));
    } else {
        let value = format!("{} (took {})", when(p.updated), took((p.updated - p.created).max(0)));
        fact(out, "Finished", "", &value);
    }
    out.push_str("</table>\n");

    // ---- failed jobs
    if !rows.is_empty() {
        // Include the "Also fails in" column only if at least one job has matches.
        let me = origin(&p.ref_);
        let others: Vec<Vec<Origin>> = rows.iter().map(|(stack, job)| also.others(stack, job, me)).collect();
        let column = others.iter().any(|o| !o.is_empty());
        let _ = write!(
            out,
            "<h2>Failed jobs</h2>\n<table>\n\
             <colgroup><col class=\"stack\"><col><col class=\"stage\"><col class=\"reason\">{}\
             <col class=\"log\"></colgroup>\n\
             <tr><th>Stack</th><th>Job</th><th>Stage</th><th>Reason</th>{}<th>Log</th></tr>\n",
            if column { "<col class=\"also\">" } else { "" },
            if column { "<th title=\"Other branches and pull requests whose latest pipeline fails the same job\">\
                         Also fails in</th>" } else { "" },
        );
        for ((stack, job), others) in rows.iter().zip(&others) {
            job_row(out, &links, stack, job, st.has_excerpt(job.id), column.then_some(others.as_slice()));
        }
        out.push_str("</table>\n");
    }
    if !truncated.is_empty() {
        let _ = write!(
            out,
            "<p class=\"sub\">Only the first 200 failed jobs are listed for: {}.</p>\n",
            Esc(&truncated.join(", "))
        );
    }

    // ---- running jobs
    let busy = going && p.active_at > 0;
    if busy {
        let _ = write!(
            out,
            "<h2>Running jobs</h2>\n<p class=\"sub\">As of {}: {}.</p>\n",
            when(p.active_at),
            active_summary(p, true)
        );
        let jobs = longest_running(p);
        if !jobs.is_empty() {
            // Shrink-wrap table width so durations sit close to job names.
            out.push_str("<table class=\"fit\">\n<tr><th>Stack</th><th>Job</th><th>Running for</th>");
            out.push_str(USUALLY);
            out.push_str("</tr>\n");
            for (stack, job) in &jobs {
                let _ = write!(out, "<tr>{}{}</tr>\n", job_cells(&links, stack, job.id, &job.name), running_for(st, stack, job, p.active_at));
            }
            out.push_str("</table>\n");
            let running = active_totals(&p.active()).0 as usize;
            if running > jobs.len() {
                let _ = write!(
                    out,
                    "<p class=\"sub\">These are the longest-running; {} are not listed.</p>\n",
                    plural(running - jobs.len(), "more running job")
                );
            }
        }
    }

    // ---- stacks: a row for each one that needs attention, counts for the rest
    if !p.stacks.is_empty() {
        const QUIET: [(&str, &str); 4] = [
            ("success", "passed"),
            ("skipped", "skipped"),
            ("canceled", "canceled"),
            ("created", "not started yet"),
        ];
        // A stack whose jobs are being generated gets a row too: what its
        // generate job in the parent does is all there is to say about it.
        let generating: HashMap<&str, Generate> = match busy {
            true => p.ungenerated().into_iter().filter(|(_, g)| *g != Generate::Unknown).collect(),
            false => HashMap::new(),
        };
        let quiet = |s: &crate::state::Stack| {
            QUIET.iter().any(|q| q.0 == s.effective_status()) && !generating.contains_key(s.name.as_str())
        };
        // Where a stack sorts: one that generates as a running one, one whose
        // generate job waits for a runner as a pending one.
        let order = |s: &crate::state::Stack| match generating.get(s.name.as_str()) {
            Some(Generate::Running(_)) => rank("running"),
            Some(_) => rank("pending"),
            None => rank(s.effective_status()),
        };
        let mut active: Vec<&crate::state::Stack> = p.stacks.iter().filter(|s| !quiet(s)).collect();
        active.sort_by_key(|s| (order(s), s.name.as_str()));
        out.push_str("<h2>Stacks</h2>\n");
        if !active.is_empty() {
            let _ = write!(
                out,
                "<table class=\"fit\">\n<tr><th>Stack</th><th>Status</th><th>Progress</th><th>Jobs</th>{}\
                 <th>Failed jobs</th></tr>\n",
                if busy { "<th>Running</th><th title=\"Jobs waiting for a runner\">Waiting</th>" } else { "" },
            );
            for s in active {
                if let Some(g) = generating.get(s.name.as_str()) {
                    generating_row(out, &s.name, *g, p.active_at);
                    continue;
                }
                let status = s.effective_status();
                out.push_str("<tr><td>");
                match &s.child {
                    Some(c) => {
                        let _ = write!(out, "<a href=\"{}\">{}</a>", Esc(&links.pipeline(c.id)), Esc(&s.name));
                    }
                    None => {
                        let _ = write!(out, "{}", Esc(&s.name));
                    }
                }
                let failed = s.child.as_ref().map_or(0, |c| c.failed.iter().filter(|j| !j.allow_failure).count());
                let counts = s.child.as_ref().filter(|c| c.jobs_total > 0).map(|c| (c.jobs_done, c.jobs_total));
                let progress = if is_done(status) {
                    "<td></td>".to_string()
                } else {
                    progress_cell(counts, failed > 0, 0)
                };
                let number = |n: usize| if n > 0 { n.to_string() } else { String::new() };
                let now = match s.child.as_ref().map(|c| &c.active) {
                    _ if !busy => String::new(),
                    Some(a) if !is_done(status) => format!(
                        "<td class=\"num\">{}</td><td class=\"num\">{}</td>",
                        number(a.running_total as usize),
                        number(a.pending as usize)
                    ),
                    _ => "<td class=\"num\"></td><td class=\"num\"></td>".to_string(),
                };
                let _ = write!(
                    out,
                    "</td><td class=\"{}\">{} {}</td>{progress}{}{now}<td class=\"num\">{}</td></tr>\n",
                    class(status),
                    symbol(status),
                    Esc(status),
                    jobs_cell(counts, 0),
                    number(failed),
                );
            }
            out.push_str("</table>\n");
        }
        let counts: Vec<String> = QUIET
            .iter()
            .map(|(status, word)| (p.stacks.iter().filter(|s| quiet(s) && s.effective_status() == *status).count(), word))
            .filter(|(n, _)| *n > 0)
            .map(|(n, word)| format!("{n} {word}"))
            .collect();
        if !counts.is_empty() {
            let _ = write!(out, "<p class=\"sub\">{}</p>\n", counts.join(" · "));
        }
    }

    // ---- superseded pipelines; the commit links to the page with their details
    if pipes.len() > 1 {
        out.push_str(
            "<h2>Earlier pipelines</h2>\n<table class=\"fit\">\n<tr><th>Pipeline</th><th>Status</th>\
             <th>Commit</th><th>Changed (UTC)</th><th>Failed jobs</th></tr>\n",
        );
        for old in pipes.iter().skip(1).take(MAX_PER_PAGE) {
            let _ = write!(
                out,
                "<tr><td><a href=\"{}\">{}</a></td><td class=\"{}\">{} {}</td><td>",
                Esc(&links.pipeline(old.id)),
                old.id,
                class(&old.status),
                symbol(&old.status),
                Esc(&old.status),
            );
            let shown = short(old.head.as_deref().unwrap_or(&old.sha));
            if is_sha(&old.sha) {
                let _ = write!(
                    out,
                    "<a href=\"/{}/commit/{}\"><code>{}</code></a>",
                    Href(&cfg.github_repo),
                    Esc(&old.sha),
                    Esc(&shown)
                );
            } else {
                let _ = write!(out, "<code>{}</code>", Esc(&shown));
            }
            let failed = old.failed_count();
            let _ = write!(
                out,
                "</td><td>{}</td><td class=\"num\">{}</td></tr>\n",
                when_short(old.updated),
                if failed > 0 { failed.to_string() } else { String::new() },
            );
        }
        out.push_str("</table>\n");
        if pipes.len() - 1 > MAX_PER_PAGE {
            let _ = write!(
                out,
                "<p class=\"sub\">{} older pipelines are not shown.</p>\n",
                pipes.len() - 1 - MAX_PER_PAGE
            );
        }
    }
}

fn is_done(status: &str) -> bool {
    matches!(status, "success" | "failed" | "canceled" | "skipped")
}

const SECTIONS: [&str; 3] = ["Running", "Finished in the last 24 hours", "Older"];
const ANCHORS: [&str; 3] = ["running", "recent", "older"];
/// The jobs that have been running the longest, listed under the running pipelines.
const SLOW: &str = "Longest-running jobs";
const SLOW_ANCHOR: &str = "jobs";
/// How many of them the plain-text overview lists.
const SLOW_TEXT: usize = 5;
/// The jobs that wait for a runner by the tags they need, listed under those.
const WAITING: &str = "Jobs waiting for a runner";
const WAITING_ANCHOR: &str = "waiting";
/// The page that lists those jobs themselves, without the extension. It is
/// linked with one, so that it is found without a rule for it in nginx.
const WAITING_PAGE: &str = "/waiting";
/// What "usually" stands for where it is said of the wait for a runner.
const WAIT_USUALLY: &str = "Median wait of running jobs with these tags that got a runner in the last hour. \
                            Jobs still waiting skew high, because jobs that got a runner quickly are already running.";

/// The latest pipeline of every ref, newest first, split into `SECTIONS`.
fn latest(st: &State, now: i64) -> [Vec<&Pipeline>; 3] {
    let mut out: [Vec<&Pipeline>; 3] = Default::default();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for p in st.pipelines.values().rev() {
        if !seen.insert(&p.ref_) {
            continue;
        }
        let section = match (is_done(&p.status), p.updated >= now - 86400) {
            (false, _) => 0,
            (true, true) => 1,
            (true, false) => 2,
        };
        out[section].push(p);
    }
    out
}

fn index(st: &State, cfg: &Config, now: i64) -> String {
    let links = Links { cfg };
    let mut out = String::with_capacity(64 << 10);
    page_start(&mut out, &format!("GitLab CI status: {}", cfg.github_repo), Some("/index.txt"), None);
    let _ = write!(out, "<h1>GitLab CI status: {}</h1>\n", Esc(&cfg.github_repo));
    let sections = latest(st, now);
    // These belong to the running pipelines, so they are listed with them.
    let slow = if sections[0].is_empty() { Vec::new() } else { longest_running_all(st, MAX_RUNNING) };
    let (waiting, unknown) = if sections[0].is_empty() { (Vec::new(), 0) } else { waiting_all(st) };
    let mut jump = String::new();
    for (i, rows) in sections.iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
        let _ = write!(
            jump,
            "{}<a href=\"#{}\">{} ({})</a>",
            if jump.is_empty() { "" } else { " · " },
            ANCHORS[i],
            SECTIONS[i],
            rows.len()
        );
        if i == 0 && !slow.is_empty() {
            let _ = write!(jump, " · <a href=\"#{SLOW_ANCHOR}\">{SLOW}</a>");
        }
        if i == 0 && !waiting.is_empty() {
            let _ = write!(jump, " · <a href=\"#{WAITING_ANCHOR}\">{WAITING}</a>");
        }
        if i == 0 {
            let _ = write!(jump, " · <a href=\"{FLOOR_PAGE}.html\">3D floor</a>");
        }
    }
    // The floor is there when no pipeline runs too: it is then empty, and fills when one starts.
    if sections[0].is_empty() {
        let _ = write!(jump, "{}<a href=\"{FLOOR_PAGE}.html\">3D floor</a>", if jump.is_empty() { "" } else { " · " });
    }
    let _ = write!(out, "<p>{jump}</p>\n");
    for (section, rows) in sections.iter().enumerate() {
        if rows.is_empty() {
            continue;
        }
        // Every column but Branch has a fixed width, so columns line up across
        // the tables even though only the first one has a progress bar. Cells
        // are short enough that a row never needs a second line.
        let running = section == 0;
        let total = busy_total(st, true).filter(|_| running).map(|t| format!("<p class=\"sub\">In total: {t}.</p>\n"));
        let _ = write!(
            out,
            "<h2 id=\"{}\">{} ({})</h2>\n{}<table class=\"pipes\">\n\
             <colgroup><col class=\"status\"><col class=\"pr\"><col>{}<col class=\"jobs\"><col class=\"count\">\
             <col class=\"stacks\"><col class=\"time\"><col class=\"id\"></colgroup>\n\
             <tr><th>Status</th><th>PR</th><th>Branch</th>{}<th>Jobs</th><th>Failed jobs</th>\
             <th>Failed stacks</th><th>Changed</th><th>Pipeline</th></tr>\n",
            ANCHORS[section],
            SECTIONS[section],
            rows.len(),
            total.unwrap_or_default(),
            if running { "<col class=\"progress\">" } else { "" },
            if running { "<th>Progress</th>" } else { "" },
        );
        for p in rows {
            let failed = p.failed_count();
            let stacks = failed_stacks(p);
            let failing = failed > 0 || !stacks.is_empty();
            let progress = if running {
                progress_cell(p.jobs_progress(), failing, p.unstarted())
            } else {
                String::new()
            };
            let jobs = jobs_cell(p.jobs_progress(), p.unstarted());
            if running && p.status == "running" {
                // Every row here is running; what differs is whether something
                // has failed already.
                let _ = write!(
                    out,
                    "<tr><td class=\"{}\" title=\"running, {}\">{}",
                    if failing { "failed" } else { "running" },
                    if failing { "with failed jobs" } else { "no failures so far" },
                    if failing { "✗ failing" } else { "● passing" },
                );
            } else {
                let _ = write!(
                    out,
                    "<tr><td class=\"{}\">{} {}",
                    class(&p.status),
                    symbol(&p.status),
                    Esc(&p.status)
                );
            }
            out.push_str("</td>");
            out.push_str(&ref_cells(st, &p.ref_, ref_url(cfg, &p.ref_).as_deref(), ""));
            let mut count = if failed > 0 { failed.to_string() } else { String::new() };
            if !p.loading().is_empty() {
                count.push_str(if failed > 0 { " (loading)" } else { "loading" });
            }
            let _ = write!(
                out,
                "{progress}{jobs}<td class=\"num\">{}</td><td title=\"{}\">{}</td>\
                 <td title=\"{}\">{}</td><td><a href=\"{}\">{}</a></td></tr>\n",
                count,
                Esc(&stacks.join(", ")),
                Esc(&clip_list(&stacks, 22)),
                when(p.updated),
                ago(now - p.updated),
                Esc(&links.pipeline(p.id)),
                p.id,
            );
        }
        out.push_str("</table>\n");
        if running && !slow.is_empty() {
            // The running time is as wide as Status of the table above, and Stack
            // and Job take the room of its columns after Branch, so the two
            // tables line up at both ends. The usual time comes right after the
            // running time, to be read with it, and takes its width from Branch.
            let _ = write!(
                out,
                "<h3 id=\"{SLOW_ANCHOR}\">{SLOW}</h3>\n<table>\n\
                 <colgroup><col class=\"status\"><col class=\"time\"><col class=\"pr\"><col><col class=\"stack\">\
                 <col class=\"job\"></colgroup>\n\
                 <tr><th>Running for</th>{USUALLY}<th>PR</th><th>Branch</th><th>Stack</th><th>Job</th></tr>\n"
            );
            for (p, stack, job) in &slow {
                let _ = write!(
                    out,
                    "<tr>{}{}{}</tr>\n",
                    running_for(st, stack, job, p.active_at),
                    pipeline_cells(st, cfg, p),
                    job_cells(&links, stack, job.id, &job.name)
                );
            }
            out.push_str("</table>\n");
        }
        if running && !waiting.is_empty() {
            // As wide as the tables above, with its first three columns as wide
            // as theirs. As there, the time of the past is next to the current
            // one, dimmed, under a header that says what it is.
            let _ = write!(
                out,
                "<h3 id=\"{WAITING_ANCHOR}\">{WAITING}</h3>\n<table>\n\
                 <colgroup><col class=\"status\"><col class=\"time\"><col class=\"pr\"><col></colgroup>\n\
                 <tr><th title=\"Longest wait among jobs needing these tags. Not a queue position: GitLab does not \
                 assign jobs in arrival order.\">Waiting for</th>\
                 <th><abbr title=\"{WAIT_USUALLY}\">Usually</abbr></th><th>Jobs</th>\
                 <th title=\"Tags a runner must have to pick up these jobs\">Runner tags</th></tr>\n"
            );
            for q in &waiting {
                // The tags lead to the jobs themselves.
                let tags = match q.tags {
                    "" => "<span class=\"other\">none</span>".to_string(),
                    tags => format!("<code>{}</code>", Esc(tags)),
                };
                let tags = format!("<a href=\"{WAITING_PAGE}.html#{}\">{tags}</a>", Esc(&q.anchor()));
                let longest = if q.longest > 0 { took(q.longest) } else { String::new() };
                let usual = match q.usual {
                    Some((median, jobs)) => format!(
                        "<td class=\"num other\" title=\"Median wait of {} that got a runner in the last hour\">{}</td>",
                        plural(jobs, "running job"),
                        took(median)
                    ),
                    None => "<td class=\"num\"></td>".into(),
                };
                let _ = write!(
                    out,
                    "<tr><td class=\"num\">{longest}</td>{usual}<td class=\"num\">{}</td><td>{tags}</td></tr>\n",
                    q.jobs
                );
            }
            out.push_str("</table>\n");
            if unknown > 0 {
                let _ = write!(out, "<p class=\"sub\">{}</p>\n", unknown_tags(unknown));
            }
        }
    }
    if st.pipelines.is_empty() {
        out.push_str("<p>No pipelines loaded yet.</p>\n");
    }
    page_end(&mut out);
    out
}

fn ref_page(st: &State, cfg: &Config, also: &Elsewhere, ref_: &str, pipes: &[&Pipeline]) -> String {
    let links = Links { cfg };
    let text = ref_url(cfg, ref_).map(|url| format!("{url}.txt"));
    let mut out = String::with_capacity(16 << 10);
    // The tab icon shows the state of the newest pipeline.
    let status = pipes.first().map(|p| p.status.as_str());
    // Normally one branch; the mirror names them pr<number>_<branch>.
    let mut branches: Vec<String> = Vec::new();
    for p in pipes {
        let branch = format!("<code>{}</code>", Esc(branch_name(st, &p.ref_)));
        if !branches.contains(&branch) {
            branches.push(branch);
        }
    }
    match pr_ref(ref_) {
        Some((n, _)) => {
            page_start(
                &mut out,
                &format!("#{n} · {} GitLab CI", cfg.github_repo),
                text.as_deref(),
                status,
            );
            let _ = write!(
                out,
                "<p><a href=\"/\">All pipelines</a></p>\n<h1>{} <a href=\"{}\">#{n}</a></h1>\n",
                Esc(&cfg.github_repo),
                Esc(&links.github(&format!("pull/{n}"))),
            );
        }
        None => {
            page_start(
                &mut out,
                &format!("{ref_} · {} GitLab CI", cfg.github_repo),
                text.as_deref(),
                status,
            );
            let _ = write!(
                out,
                "<p><a href=\"/\">All pipelines</a></p>\n<h1>{} <code>{}</code></h1>\n",
                Esc(&cfg.github_repo),
                Esc(ref_),
            );
        }
    }
    detail(&mut out, st, cfg, also, &[("Branch", branches.join(", "))], pipes);
    page_end(&mut out);
    out
}

fn commit_page(st: &State, cfg: &Config, also: &Elsewhere, sha: &str, pipes: &[&Pipeline]) -> String {
    let links = Links { cfg };
    let mut out = String::with_capacity(16 << 10);
    let text = format!("/{}/commit/{sha}.txt", cfg.github_repo);
    let status = pipes.first().map(|p| p.status.as_str());
    page_start(
        &mut out,
        &format!("{} · {} GitLab CI", &sha[..10], cfg.github_repo),
        Some(&text),
        status,
    );
    let _ = write!(
        out,
        "<p><a href=\"/\">All pipelines</a></p>\n<h1>{} commit <a href=\"{}\"><code>{}</code></a></h1>\n",
        Esc(&cfg.github_repo),
        Esc(&links.github(&format!("commit/{sha}"))),
        Esc(&sha[..10]),
    );
    // Link back to the PR or branch pages associated with this commit.
    let refs: BTreeSet<&str> = pipes.iter().map(|p| p.ref_.as_str()).collect();
    let mut lead_rows: Vec<(&str, String)> = Vec::new();
    for ref_ in refs {
        let Some(url) = ref_url(cfg, ref_) else { continue };
        match pr_ref(ref_) {
            Some((n, _)) => lead_rows.push((
                "Pull request",
                format!("<a href=\"{}\">#{n}</a> <code>{}</code>", Href(&url), Esc(branch_name(st, ref_))),
            )),
            None => lead_rows.push(("Branch", format!("<a href=\"{}\"><code>{}</code></a>", Href(&url), Esc(ref_)))),
        }
    }
    detail(&mut out, st, cfg, also, &lead_rows, pipes);
    page_end(&mut out);
    out
}

/// 404 body returned when a requested job log excerpt does not exist yet.
fn no_excerpt(cfg: &Config) -> String {
    let full = format!("{}/{}/-/jobs/<id>/raw", cfg.gitlab_url, cfg.project);
    if cfg.excerpt == 0 {
        return format!("log excerpts are turned off on this site; full log of a job: {full}\n");
    }
    format!(
        "no log excerpt for this job id (yet). Excerpts exist for failed jobs of the last {} days and are fetched \
         shortly after a job failed, or within the hour after this service restarted: try again in a few \
         minutes. Full log of a job: {full}\n",
        cfg.retention / 86400
    )
}

fn not_found(cfg: &Config) -> String {
    let mut out = String::new();
    page_start(&mut out, "No pipeline found", None, None);
    let _ = write!(
        out,
        "<h1>No pipeline found</h1>\n\
         <p>There is no GitLab CI pipeline for this URL from the last {} days. Pipelines only exist \
         for pull requests and branches of {} that were mirrored to GitLab, and commit pages need \
         the full 40-character hash.</p>\n<p><a href=\"/\">All pipelines</a></p>\n",
        cfg.retention / 86400,
        Esc(&cfg.github_repo),
    );
    page_end(&mut out);
    out
}

// ---- Plain-text output: compact format using job IDs with a single URL
// template per page, 7-character spec hashes, and only failed jobs.

/// `hdf5@1.14 /5ksylb6wgffwacf4sutwv6loaib2kt72 E4S` -> `hdf5@1.14 /5ksylb6 E4S`
fn short_name(name: &str) -> String {
    let words: Vec<&str> = name
        .split(' ')
        .map(|w| match w.strip_prefix('/') {
            Some(hash) if hash.len() == 32 && hash.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) => {
                &w[..8]
            }
            _ => w,
        })
        .collect();
    words.join(" ")
}

/// Display name for a mirrored PR branch: GitHub's `owner:branch` if known,
/// otherwise the bare branch name.
fn branch_name<'a>(st: &'a State, ref_: &'a str) -> &'a str {
    st.label(ref_).unwrap_or_else(|| pr_ref(ref_).map_or(ref_, |(_, branch)| branch))
}

/// 5642 -> `5,642`
fn thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Renders a progress bar table cell with percentage and exact-count tooltip.
/// Sets the bar red when `bad` is true. While `unstarted > 0` stacks still have
/// their jobs generated, the jobs so far are a preliminary count: the bar has a
/// dashed track and a dimmed percentage, or reads "generating" before any
/// stack has its jobs.
fn progress_cell(progress: Option<(u32, u32)>, bad: bool, unstarted: usize) -> String {
    let more = || format!("{} still being generated", plural_be(unstarted, "stack"));
    match progress {
        None if unstarted > 0 => format!("<td class=\"other\" title=\"{}\">generating</td>", more()),
        None => "<td></td>".to_string(),
        Some((done, total)) => format!(
            "<td title=\"{} of {}{} jobs done{}\"><span class=\"bar{}{}\"><span style=\"width:{pct}%\"></span></span>\
             <span class=\"pct\">{pct}%</span></td>",
            thousands(done),
            if unstarted > 0 { "at least " } else { "" },
            thousands(total),
            if unstarted > 0 { format!(" so far; {}, so more will come", more()) } else { String::new() },
            if bad { " bad" } else { "" },
            if unstarted > 0 { " prelim" } else { "" },
            pct = done as u64 * 100 / total.max(1) as u64,
        ),
    }
}

/// Renders a pipeline's total job count as a table cell.
fn jobs_cell(progress: Option<(u32, u32)>, unstarted: usize) -> String {
    match progress {
        None => "<td class=\"num\"></td>".to_string(),
        // A lower bound is marked in front, so the digits stay right-aligned.
        Some((_, total)) => format!(
            "<td class=\"num\">{}{}</td>",
            if unstarted > 0 { "≥ " } else { "" },
            thousands(total)
        ),
    }
}

/// A row of the Stacks table for a stack whose jobs are being generated, as
/// of `at`: its generate job runs, or waits for a runner. It counts as one
/// running or waiting job, which is what the parent's own job is.
fn generating_row(out: &mut String, name: &str, g: Generate, at: i64) {
    let (class, text, title, cells) = match g {
        Generate::Running(since) => {
            ("running", "● generating", format!("Its jobs are being generated, since {}", when(since)), (1, ""))
        }
        _ => ("other", "○ waiting", "The job that generates its jobs waits for a runner".to_string(), (0, "1")),
    };
    let since = match g {
        Generate::Running(t) | Generate::Waiting(t) if t > 0 => format!(" for {}", took((at - t).max(0))),
        _ => String::new(),
    };
    let _ = write!(
        out,
        "<tr><td>{}</td><td class=\"{class}\" title=\"{}\">{text}{since}</td><td></td><td class=\"num\"></td>\
         <td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\"></td></tr>\n",
        Esc(name),
        Esc(&title),
        if cells.0 > 0 { "1" } else { "" },
        cells.1,
    );
}

fn failed_stacks(p: &Pipeline) -> Vec<&str> {
    p.stacks.iter().filter(|s| s.effective_status() == "failed").map(|s| s.name.as_str()).collect()
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// `1 stack is`, `3 stacks are`.
fn plural_be(n: usize, what: &str) -> String {
    format!("{} {}", plural(n, what), if n == 1 { "is" } else { "are" })
}

/// Returns whether any job was listed.
fn pipeline_text(out: &mut String, st: &State, cfg: &Config, also: &Elsewhere, p: &Pipeline) -> bool {
    let short = |sha: &str| sha.get(..10).unwrap_or(sha).to_string();
    let _ = write!(out, "pipeline {} {}", p.id, p.status);
    if let (true, Some((done, total))) = (!is_done(&p.status), p.jobs_progress()) {
        let more = if p.unstarted() > 0 { "+" } else { "" };
        let _ = write!(out, " ({done}/{total}{more} jobs done)");
    }
    out.push_str(", commit ");
    match &p.head {
        Some(head) => {
            let _ = write!(out, "{} (CI merge commit {})", short(head), short(&p.sha));
        }
        None => out.push_str(&short(&p.sha)),
    }
    let _ = write!(out, ", created {}, last change {}", when(p.created), when(p.updated));
    if matches!(p.status.as_str(), "success" | "failed" | "canceled") {
        let _ = write!(out, ", took {}", took((p.updated - p.created).max(0)));
    }
    out.push('\n');
    if p.bridges_dirty && p.stacks.is_empty() {
        out.push_str("details not loaded yet\n");
        return false;
    }

    let mut groups: Vec<(&str, &[Job], bool)> = vec![("parent pipeline", &p.failed, p.truncated)];
    for s in &p.stacks {
        if let Some(c) = &s.child {
            groups.push((&s.name, &c.failed, c.truncated));
        }
    }
    let hard: usize = groups.iter().map(|g| g.1.iter().filter(|j| !j.allow_failure).count()).sum();
    let allowed: usize = groups.iter().map(|g| g.1.len()).sum::<usize>() - hard;
    let loading = p.loading();
    let me = origin(&p.ref_);
    if hard > 0 {
        let _ = write!(out, "{}:\n", plural(hard, "failed job"));
        for (i, (stack, jobs, _)) in groups.iter().enumerate() {
            if jobs.iter().all(|j| j.allow_failure) {
                continue;
            }
            let _ = write!(out, "{stack}:\n");
            for j in jobs.iter().filter(|j| !j.allow_failure) {
                let _ = write!(out, "  {} {}", j.id, short_name(&j.name));
                if !j.reason.is_empty() && j.reason != "script_failure" {
                    let _ = write!(out, " [{}]", j.reason);
                }
                // Note excerpt availability inline so readers know before requesting it.
                out.push_str(match st.excerpts.get(&j.id) {
                    _ if cfg.excerpt == 0 => "",
                    Some(true) => "",
                    Some(false) => " (no log excerpt)",
                    None => " (log excerpt not fetched yet)",
                });
                // The first group is the parent's own jobs, which have no stack.
                let others = also.others(if i == 0 { "" } else { stack }, j, me);
                if !others.is_empty() {
                    let _ = write!(out, " (also fails in {})", also_text(&others, 5));
                }
                out.push('\n');
            }
        }
    } else if loading.is_empty() {
        out.push_str(match p.status.as_str() {
            "running" | "pending" | "created" => "no failed jobs so far\n",
            _ => "no failed jobs\n",
        });
    }
    if allowed > 0 {
        let _ = write!(out, "{} allowed to fail, not listed\n", plural(allowed, "more failed job"));
    }
    let truncated: Vec<&str> = groups.iter().filter(|g| g.2).map(|g| g.0).collect();
    if !truncated.is_empty() {
        let _ = write!(out, "only the first 200 failed jobs are listed for: {}\n", truncated.join(", "));
    }
    if !loading.is_empty() {
        let _ = write!(out, "failed jobs not loaded yet for: {}\n", loading.join(", "));
    }
    if !p.stacks.is_empty() {
        let _ = write!(out, "stacks: {}\n", stack_summary(p));
    }
    if !is_done(&p.status) && p.active_at > 0 {
        let generating: Vec<String> = p
            .ungenerated()
            .into_iter()
            .filter_map(|(name, g)| match g {
                Generate::Running(t) => Some(format!("{name} (for {})", took((p.active_at - t).max(0)))),
                Generate::Waiting(t) if t > 0 => {
                    Some(format!("{name} (waiting for a runner for {})", took((p.active_at - t).max(0))))
                }
                Generate::Waiting(_) => Some(format!("{name} (waiting for a runner)")),
                Generate::Unknown => None,
            })
            .collect();
        if !generating.is_empty() {
            let _ = write!(out, "jobs being generated: {}\n", generating.join(", "));
        }
    }
    if !is_done(&p.status) && p.active_at > 0 {
        let _ = write!(out, "{}, as of {}\n", active_summary(p, false), when(p.active_at));
        let jobs = longest_running(p);
        if !jobs.is_empty() {
            out.push_str("longest-running jobs:\n");
        }
        for (stack, j) in jobs.iter().take(5) {
            let usual = usual_text(st, stack, j, p.active_at);
            let stack = if stack.is_empty() { "parent pipeline" } else { stack };
            let _ = write!(
                out,
                "  {stack}: {} {}, {}{usual}\n",
                j.id,
                short_name(&j.name),
                took((p.active_at - j.started).max(0))
            );
        }
    }
    hard > 0
}

/// The newest pipeline in full, the superseded ones as one line each.
fn pipelines_text(out: &mut String, st: &State, cfg: &Config, also: &Elsewhere, pipes: &[&Pipeline]) {
    let Some(newest) = pipes.first() else { return };
    let listed = pipeline_text(out, st, cfg, also, newest);
    if pipes.len() > 1 {
        out.push_str("older pipelines:\n");
        for p in pipes.iter().skip(1).take(10) {
            let _ = write!(out, "  {} {}, {}", p.id, p.status, when(p.updated));
            let failed = p.failed_count();
            if failed > 0 {
                let _ = write!(out, ", {}", plural(failed, "failed job"));
            }
            out.push('\n');
        }
        if pipes.len() > 11 {
            let _ = write!(out, "  and {} more\n", pipes.len() - 11);
        }
    }
    if listed {
        if cfg.excerpt > 0 {
            let _ = write!(out, "end of a job's log: /{}/{EXCERPT_DIR}/<id>.txt\n", cfg.github_repo);
        }
        let _ = write!(out, "full log: {}/{}/-/jobs/<id>/raw\n", cfg.gitlab_url, cfg.project);
    }
}

fn ref_text(st: &State, cfg: &Config, also: &Elsewhere, ref_: &str, pipes: &[&Pipeline]) -> String {
    let mut out = String::with_capacity(2 << 10);
    match pr_ref(ref_) {
        Some((n, _)) => {
            let mut branches: Vec<&str> = Vec::new();
            for p in pipes {
                let branch = branch_name(st, &p.ref_);
                if !branches.contains(&branch) {
                    branches.push(branch);
                }
            }
            let _ = write!(out, "{} #{n} ({}) GitLab CI\n", cfg.github_repo, branches.join(", "));
        }
        None => {
            let _ = write!(out, "{} branch {ref_} GitLab CI\n", cfg.github_repo);
        }
    }
    pipelines_text(&mut out, st, cfg, also, pipes);
    out
}

fn commit_text(st: &State, cfg: &Config, also: &Elsewhere, sha: &str, pipes: &[&Pipeline]) -> String {
    let mut out = String::with_capacity(2 << 10);
    let refs: BTreeSet<String> = pipes
        .iter()
        .map(|p| match pr_ref(&p.ref_) {
            Some((n, _)) => format!("#{n} ({})", branch_name(st, &p.ref_)),
            None => format!("branch {}", p.ref_),
        })
        .collect();
    let refs: Vec<String> = refs.into_iter().collect();
    let _ = write!(out, "{} commit {sha}, {} GitLab CI\n", cfg.github_repo, refs.join(", "));
    pipelines_text(&mut out, st, cfg, also, pipes);
    out
}

fn index_text(st: &State, cfg: &Config, now: i64) -> String {
    let mut out = String::with_capacity(16 << 10);
    let _ = write!(
        out,
        "{repo} GitLab CI: latest pipeline of every branch, last {} days\n\
         failed jobs of a pull request: /{repo}/pull/<number>\n",
        cfg.retention / 86400,
        repo = cfg.github_repo,
    );
    for (title, rows) in SECTIONS.iter().zip(latest(st, now)) {
        if rows.is_empty() {
            continue;
        }
        let _ = write!(out, "\n{}:\n", title.to_lowercase());
        if let (true, Some(total)) = (*title == SECTIONS[0], busy_total(st, false)) {
            let _ = write!(out, "in total: {total}\n");
        }
        for p in rows {
            match pr_ref(&p.ref_) {
                Some((n, _)) => {
                    let _ = write!(out, "#{n} {}: {}", branch_name(st, &p.ref_), p.status);
                }
                None => {
                    let _ = write!(out, "{}: {}", p.ref_, p.status);
                }
            }
            if let (true, Some((done, total))) = (!is_done(&p.status), p.jobs_progress()) {
                let more = if p.unstarted() > 0 { "+" } else { "" };
                let _ = write!(out, " {done}/{total}{more} jobs");
            }
            let failed = p.failed_count();
            if failed > 0 {
                let _ = write!(out, ", {}", plural(failed, "failed job"));
            }
            let stacks = failed_stacks(p);
            if !stacks.is_empty() {
                let _ = write!(out, ", failed stacks: {}", stacks.join(", "));
            }
            out.push('\n');
        }
        let slow = if *title == SECTIONS[0] { longest_running_all(st, SLOW_TEXT) } else { Vec::new() };
        if !slow.is_empty() {
            let _ = write!(out, "\n{}:\n", SLOW.to_lowercase());
        }
        for (p, stack, j) in slow {
            match pr_ref(&p.ref_) {
                Some((n, _)) => {
                    let _ = write!(out, "#{n}");
                }
                None => out.push_str(&p.ref_),
            }
            let usual = usual_text(st, stack, j, p.active_at);
            let stack = if stack.is_empty() { "parent pipeline" } else { stack };
            let _ = write!(
                out,
                " {stack}: {} {}, {}{usual}",
                j.id,
                short_name(&j.name),
                took((p.active_at - j.started).max(0))
            );
            if superseded(st, p) {
                let _ = write!(out, " (older pipeline {})", p.id);
            }
            out.push('\n');
        }
        let (waiting, unknown) = if *title == SECTIONS[0] { waiting_all(st) } else { (Vec::new(), 0) };
        if !waiting.is_empty() {
            let _ = write!(
                out,
                "\n{}, by runner tags (full list: {WAITING_PAGE}.txt):\n",
                WAITING.to_lowercase()
            );
        }
        for q in &waiting {
            let _ = write!(out, "{}", plural(q.jobs as usize, "job"));
            if q.longest > 0 {
                let _ = write!(out, ", longest {}", took(q.longest));
            }
            if let Some((median, _)) = q.usual {
                let _ = write!(out, " (usually {})", took(median));
            }
            let _ = write!(out, ": {}\n", if q.tags.is_empty() { "no tags" } else { q.tags });
        }
        if !waiting.is_empty() && unknown > 0 {
            let _ = write!(out, "{}: tags unknown\n", plural(unknown as usize, "more job"));
        }
    }
    out
}

/// What is said under a table of waiting jobs of those that are not in it.
fn unknown_tags(jobs: u32) -> String {
    let more = plural(jobs as usize, "more waiting job");
    format!("{more} with unknown tags (GitLab lists at most 100 waiting jobs per stack).")
}

/// The page of the jobs that wait for a runner, which the rows of the table on
/// the overview lead to: a table for each set of tags, in the order of that table.
fn waiting_page(st: &State, cfg: &Config) -> String {
    let links = Links { cfg };
    let mut out = String::with_capacity(32 << 10);
    let title = format!("{} {}", cfg.github_repo, WAITING.to_lowercase());
    page_start(&mut out, &title, Some(&format!("{WAITING_PAGE}.txt")), None);
    let _ = write!(out, "<p><a href=\"/\">All pipelines</a></p>\n<h1>{}</h1>\n", Esc(&title));
    let (waiting, unknown) = waiting_all(st);
    if !waiting.is_empty() {
        out.push_str(
            "<p class=\"sub\">Grouped by runner tags, as of each pipeline's last check. \
             GitLab does not assign jobs in arrival order.</p>\n",
        );
    } else if unknown == 0 {
        out.push_str("<p>No jobs waiting for a runner.</p>\n");
    }
    for q in &waiting {
        let tags = match q.tags {
            "" => "No tags".to_string(),
            tags => format!("<code>{}</code>", Esc(tags)),
        };
        let _ = write!(out, "<h2 id=\"{}\">{tags}</h2>\n<p class=\"sub\">{}", Esc(&q.anchor()), plural(q.jobs as usize, "job"));
        if q.longest > 0 {
            let _ = write!(out, ", longest wait {}", took(q.longest));
        }
        if let Some((median, jobs)) = q.usual {
            let _ = write!(
                out,
                ". <abbr title=\"{WAIT_USUALLY}\">Usual wait</abbr>: {} (median of {})",
                took(median),
                plural(jobs, "running job")
            );
        }
        // The same columns as the longest-running jobs of the overview, and the pipeline.
        out.push_str(
            ".</p>\n<table>\n<colgroup><col class=\"status\"><col class=\"pr\"><col><col class=\"stack\"><col class=\"job\">\
             <col class=\"id\"></colgroup>\n\
             <tr><th>Waiting for</th><th>PR</th><th>Branch</th><th>Stack</th><th>Job</th><th>Pipeline</th></tr>\n",
        );
        for (p, stack, job, wait) in &q.listed {
            let waited = match *wait {
                0 => "<td class=\"num\"></td>".to_string(),
                wait => format!("<td class=\"num\" title=\"since {}\">{}</td>", when(job.since), took(wait)),
            };
            let _ = write!(
                out,
                "<tr>{waited}{}{}<td><a href=\"{}\">{}</a></td></tr>\n",
                pipeline_cells(st, cfg, p),
                job_cells(&links, stack, job.id, &job.name),
                Esc(&links.pipeline(p.id)),
                p.id
            );
        }
        out.push_str("</table>\n");
    }
    if unknown > 0 {
        let _ = write!(out, "<p class=\"sub\">{}</p>\n", unknown_tags(unknown));
    }
    page_end(&mut out);
    out
}

fn waiting_text(st: &State, cfg: &Config) -> String {
    let mut out = String::with_capacity(8 << 10);
    let _ = write!(
        out,
        "{} GitLab CI: {}, by runner tags\n\
         \"usually\" is the median wait of running jobs with the same tags that got a runner in the last hour\n",
        cfg.github_repo,
        WAITING.to_lowercase()
    );
    let (waiting, unknown) = waiting_all(st);
    if waiting.is_empty() && unknown == 0 {
        out.push_str("\nno jobs waiting for a runner\n");
    }
    for q in &waiting {
        let _ = write!(out, "\n{}: {}", if q.tags.is_empty() { "no tags" } else { q.tags }, plural(q.jobs as usize, "job"));
        if q.longest > 0 {
            let _ = write!(out, ", longest {}", took(q.longest));
        }
        if let Some((median, _)) = q.usual {
            let _ = write!(out, " (usually {})", took(median));
        }
        out.push('\n');
        for (p, stack, job, wait) in &q.listed {
            match pr_ref(&p.ref_) {
                Some((n, _)) => {
                    let _ = write!(out, "  #{n}");
                }
                None => {
                    let _ = write!(out, "  {}", p.ref_);
                }
            }
            let stack = if stack.is_empty() { "parent pipeline" } else { stack };
            let _ = write!(out, " {stack}: {} {}", job.id, short_name(&job.name));
            if *wait > 0 {
                let _ = write!(out, ", {}", took(*wait));
            }
            let _ = write!(out, ", pipeline {}\n", p.id);
        }
    }
    if unknown > 0 {
        let _ = write!(out, "\n{}: tags unknown\n", plural(unknown as usize, "more job"));
    }
    out
}

/// The page that draws the running pipelines as the floor of a warehouse, in
/// 3D. It is the same for every site and reads what it shows from `FLOOR_DATA`.
const FLOOR_PAGE: &str = "/floor";
const FLOOR_DATA: &str = "floor.json";
const FLOOR_HTML: &str = include_str!("floor.html");

/// What `/floor` draws: every running pipeline (superseded ones too, as in
/// `busy_total`) with the jobs of its stacks, and the sets of runner tags
/// ("pools") those jobs need. Jobs are arrays to keep the file small:
/// running `[id, name, started, pool, usual, slow]`, waiting `[id, name,
/// since, pool, usual]` and failed `[id, name, reason, allowed, also]`, where
/// `also` names where else the job fails (`develop, #8009`, or nothing), and
/// `pool` is an index into `pools` and `usual` the median run time of earlier
/// runs (0 if unknown). `gone` are the pipelines that ended in the last quarter
/// of an hour, so that the page can show how one that left the floor ended.
/// `generating` are the stacks whose jobs are still to come, as `[stack, what,
/// since]`: `what` is `run` while the job that generates them runs, `wait`
/// while it waits for a runner, and empty if it is neither (yet).
/// The time itself is left out, so that the file only changes when a pipeline does.
fn floor_json(st: &State, cfg: &Config, also: &Elsewhere, now: i64) -> String {
    use serde_json::json;
    let going: Vec<&Pipeline> = st.pipelines.values().filter(|p| !is_done(&p.status) && p.active_at > 0).collect();
    // The pools: those with a job now, and those that had one running this week.
    let mut waited: BTreeMap<&str, Vec<u32>> = st.peaks.keys().map(|tags| (tags.as_str(), Vec::new())).collect();
    for (_, active) in going.iter().flat_map(|p| p.active()) {
        for job in &active.running {
            waited.entry(&job.tags).or_default();
        }
        for w in &active.waiting {
            waited.entry(&w.tags).or_default().extend(&w.started);
        }
    }
    let pool = |tags: &str| waited.keys().position(|t| *t == tags).unwrap_or(0);
    let usual = |stack: &str, name: &str| st.usual(stack, name).filter(Usual::enough);
    let jobs = |stack: &str, active: &Active, failed: &[Job], me: Origin, at: i64| {
        let run: Vec<_> = active
            .running
            .iter()
            .map(|j| {
                let u = usual(stack, &j.name);
                let slow = u.map_or(false, |u| u.exceeded(at - j.started));
                json!([j.id, short_name(&j.name), j.started, pool(&j.tags), u.map_or(0, |u| u.median), slow as u8])
            })
            .collect();
        let wait: Vec<_> = active
            .waiting
            .iter()
            .flat_map(|w| w.listed.iter().map(move |j| (w.tags.as_str(), j)))
            .map(|(tags, j)| {
                json!([j.id, short_name(&j.name), j.since, pool(tags), usual(stack, &j.name).map_or(0, |u| u.median)])
            })
            .collect();
        let fail: Vec<_> = failed
            .iter()
            .map(|j| {
                let others = also_text(&also.others(stack, j, me), 3);
                json!([j.id, short_name(&j.name), j.reason, j.allow_failure as u8, others])
            })
            .collect();
        (run, wait, fail)
    };
    let pipelines: Vec<_> = going
        .iter()
        .map(|p| {
            let mut name = match pr_ref(&p.ref_) {
                Some((n, _)) => format!("#{n} {}", branch_name(st, &p.ref_)),
                None => p.ref_.clone(),
            };
            // As in `pipeline_cells`: a pipeline that is not the newest of its
            // branch is told apart from that one, and has its page by its commit.
            let earlier = superseded(st, p);
            if earlier {
                name.push_str(" (earlier pipeline)");
            }
            let url = match earlier && is_sha(&p.sha) {
                true => Some(format!("/{}/commit/{}", cfg.github_repo, p.sha)),
                false => ref_url(cfg, &p.ref_),
            };
            let mut stacks = Vec::new();
            // The jobs of the parent itself, which is no stack and has no counts.
            if !p.active.is_empty() || !p.failed.is_empty() {
                let (run, wait, fail) = jobs("", &p.active, &p.failed, origin(&p.ref_), p.active_at);
                stacks.push(json!({ "name": "", "total": 0, "done": 0, "running": p.active.running_total,
                    "pending": p.active.pending, "run": run, "wait": wait, "fail": fail }));
            }
            for (stack, c) in p.stacks.iter().filter_map(|s| Some((s.name.as_str(), s.child.as_ref()?))) {
                let (run, wait, fail) = jobs(stack, &c.active, &c.failed, origin(&p.ref_), p.active_at);
                stacks.push(json!({ "name": stack, "total": c.jobs_total, "done": c.jobs_done,
                    "running": c.active.running_total, "pending": c.active.pending,
                    "run": run, "wait": wait, "fail": fail }));
            }
            // The stacks whose jobs are still to come, with what their generate job does.
            let generating: Vec<_> = p
                .ungenerated()
                .into_iter()
                .map(|(stack, g)| match g {
                    Generate::Running(t) => json!([stack, "run", t]),
                    Generate::Waiting(t) => json!([stack, "wait", t]),
                    Generate::Unknown => json!([stack, "", 0]),
                })
                .collect();
            json!({ "id": p.id, "name": name, "url": url, "at": p.active_at, "created": p.created,
                "unstarted": p.unstarted(), "generating": generating, "stacks": stacks })
        })
        .collect();
    let pools: Vec<_> = waited
        .iter()
        .map(|(tags, secs)| {
            let wait = median(secs.clone());
            json!({ "tags": tags, "peak": st.peak(tags), "wait": wait.map(|w| w.0), "waited": wait.map_or(0, |w| w.1) })
        })
        .collect();
    let gone: Vec<_> = st
        .pipelines
        .values()
        .filter(|p| is_done(&p.status) && p.active_at > 0 && now - p.updated < 900)
        .map(|p| json!({ "id": p.id, "status": p.status }))
        .collect();
    let mut out = json!({
        "repo": cfg.github_repo,
        "job": format!("{}/{}/-/jobs/", cfg.gitlab_url, cfg.project),
        "pools": pools,
        "pipelines": pipelines,
        "gone": gone,
    })
    .to_string();
    out.push('\n');
    out
}

/// Generates `/llms.txt` (https://llmstxt.org) describing available endpoints.
fn llms_txt(cfg: &Config) -> String {
    format!(
        "# GitLab CI status of {repo}\n\n\
         > Which CI jobs failed for a pull request of {repo}, mirrored from \
         {url}/{project} (last {days} days). Small plain-text pages.\n\n\
         Pages are plain text unless the Accept header contains text/html. \
         Append .txt or .html to a path to force a format.\n\n\
         - /{repo}/pull/<number>: latest pipeline of a pull request with its failed jobs, grouped by stack; \
         while running, also its longest-running jobs and how many jobs wait for a runner\n\
         - /{repo}/commit/<40-character sha>: the same for a commit (PR head or CI merge commit)\n\
         - /{repo}/tree/<branch>: the same for a branch such as develop\n\
         - /: latest pipeline of every branch (one line each), the longest-running jobs across all running \
         pipelines, and the jobs waiting for a runner grouped by runner tags (with longest and usual wait)\n\
         - /waiting.txt: all waiting jobs grouped by runner tags, with pull request, stack, wait time and \
         pipeline\n\
         - /sync.txt: time of the last sync with GitLab, one line (/status.json has more)\n\n\
         Failed job lines start with the GitLab job id. \"also fails in\" names other branches and pull \
         requests whose latest pipeline fails the same job, so the pull request probably did not break it. \
         For a running job, \"usually\" is the median run time of up to nine earlier runs of the same \
         package in that stack (shown from three runs on), a rough estimate since versions or variants may \
         differ. A \"!\" before it means the job has run for more than twice that median plus ten minutes: \
         a hint that it may be stuck, not a finding. For waiting jobs, \"usually\" is the median wait of \
         running jobs with the same tags that got a runner in the last hour; GitLab does not assign jobs in \
         arrival order, so the longest wait is not a queue position. \
         {excerpt}Full log of a job: \
         {url}/{project}/-/jobs/<id>/raw\n",
        excerpt = if cfg.excerpt > 0 {
            format!(
                "The end of a failed job's log, where the error usually is (about {} KB, text only): \
                 /{repo}/{EXCERPT_DIR}/<id>.txt\n",
                cfg.excerpt.div_ceil(1024),
                repo = cfg.github_repo
            )
        } else {
            String::new()
        },
        repo = cfg.github_repo,
        url = cfg.gitlab_url,
        project = cfg.project,
        days = cfg.retention / 86400,
    )
}

fn sync_line(shared: &Shared) -> String {
    let host = shared.cfg.gitlab_url.split("://").last().unwrap_or("");
    let synced = shared.synced.load(Ordering::Relaxed);
    let backlog = shared.backlog.load(Ordering::Relaxed);
    let mut out = String::new();
    if synced == 0 {
        let _ = write!(out, "Not synced with {host} yet.");
    } else {
        let iso = time::iso(synced);
        let _ = write!(out, "Last synced with {host} at {} {} UTC.", &iso[..10], &iso[11..19]);
    }
    if backlog > 0 {
        let _ = write!(out, " Still loading details of {}.", plural(backlog, "pipeline"));
    }
    out.push('\n');
    out
}

fn status_json(shared: &Shared, pipelines: usize, children: usize) -> String {
    let synced = shared.synced.load(Ordering::Relaxed);
    let mut v = serde_json::json!({
        "synced_at": if synced > 0 { Some(time::iso(synced)) } else { None },
        "started_at": time::iso(shared.started),
        "pipelines": pipelines,
        "child_pipelines": children,
        "queued_detail_requests": shared.backlog.load(Ordering::Relaxed),
        "gitlab_requests": shared.requests.load(Ordering::Relaxed),
        "webhooks_received": shared.hooks.load(Ordering::Relaxed),
        "errors": shared.errors.load(Ordering::Relaxed),
        "last_error": *shared.last_error.lock().unwrap(),
    })
    .to_string();
    v.push('\n');
    v
}

/// One rendering pass: regenerate what changed and write it out.
pub fn pass(shared: &Shared, site: &mut Site) {
    let cfg = &shared.cfg;
    let now = time::now();
    let mut files: Vec<(String, String)> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    let (pipelines, children);
    {
        let mut st = shared.state.lock().unwrap();
        let mut dirty: Vec<String> = st.dirty_refs.drain().collect();
        let st = &*st;
        (pipelines, children) = (st.pipelines.len(), st.child_parent.len());
        // Mark refs dirty if their "also fails in" cross-references changed.
        let also = Elsewhere::new(st);
        if !dirty.is_empty() || site.first_pass {
            let views = also.views(st);
            let refs: BTreeSet<&String> = views.keys().chain(site.elsewhere.keys()).collect();
            for ref_ in refs {
                if views.get(ref_) != site.elsewhere.get(ref_) && !dirty.contains(ref_) {
                    dirty.push(ref_.clone());
                }
            }
            site.elsewhere = views;
        }
        // Refresh the index every minute so relative timestamps stay current.
        if !dirty.is_empty() || site.first_pass || now - site.index_at >= 60 {
            site.index_at = now;
            files.push(("index.html".into(), index(st, cfg, now)));
            files.push(("index.txt".into(), index_text(st, cfg, now)));
            // The jobs waiting for a runner change with the pipelines of the index.
            files.push((format!("{}.html", &WAITING_PAGE[1..]), waiting_page(st, cfg)));
            files.push((format!("{}.txt", &WAITING_PAGE[1..]), waiting_text(st, cfg)));
            files.push((FLOOR_DATA.into(), floor_json(st, cfg, &also, now)));
        }
        for ref_ in dirty {
            // All mirror branches of one PR share its page.
            let number = pr_ref(&ref_).map(|(n, _)| n);
            let pipes: Vec<&Pipeline> = st
                .pipelines
                .values()
                .rev()
                .filter(|p| match number {
                    Some(n) => pr_ref(&p.ref_).map(|(m, _)| m) == Some(n),
                    None => p.ref_ == ref_,
                })
                .collect();
            let mut mine: Vec<String> = Vec::new();
            if let (Some(url), false) = (ref_url(cfg, &ref_), pipes.is_empty()) {
                files.push((format!("{}.html", &url[1..]), ref_page(st, cfg, &also, &ref_, &pipes)));
                files.push((format!("{}.txt", &url[1..]), ref_text(st, cfg, &also, &ref_, &pipes)));
                mine.extend(files[files.len() - 2..].iter().map(|f| f.0.clone()));
            }
            // One page per commit: both the PR head and the merge commit CI ran on.
            let shas: BTreeSet<&str> = pipes
                .iter()
                .flat_map(|p| [Some(p.sha.as_str()), p.head.as_deref()])
                .flatten()
                .filter(|s| is_sha(s))
                .collect();
            for sha in shas {
                let on_sha: Vec<&Pipeline> = st
                    .pipelines
                    .values()
                    .rev()
                    .filter(|p| p.sha == sha || p.head.as_deref() == Some(sha))
                    .collect();
                let rel = format!("{}/commit/{sha}", cfg.github_repo);
                files.push((format!("{rel}.html"), commit_page(st, cfg, &also, sha, &on_sha)));
                files.push((format!("{rel}.txt"), commit_text(st, cfg, &also, sha, &on_sha)));
                mine.extend(files[files.len() - 2..].iter().map(|f| f.0.clone()));
            }
            let old = if mine.is_empty() {
                site.by_ref.remove(&ref_)
            } else {
                site.by_ref.insert(ref_, mine.clone())
            };
            for rel in old.unwrap_or_default() {
                // A commit page can belong to several refs; keep it while any does.
                if !mine.contains(&rel) && !site.by_ref.values().any(|v| v.contains(&rel)) {
                    gone.push(rel);
                }
            }
        }
    }
    if site.first_pass {
        files.push(("404.html".into(), not_found(cfg)));
        let days = cfg.retention / 86400;
        files.push(("404.txt".into(), format!("no GitLab CI pipeline for this URL in the last {days} days\n")));
        files.push(("404-job.txt".into(), no_excerpt(cfg)));
        files.push(("llms.txt".into(), llms_txt(cfg)));
        files.push((format!("{}.html", &FLOOR_PAGE[1..]), FLOOR_HTML.into()));
    }
    files.push(("sync.txt".into(), sync_line(shared)));
    files.push(("status.json".into(), status_json(shared, pipelines, children)));
    for (rel, body) in &files {
        site.put(rel, body);
    }
    for rel in &gone {
        site.del(rel);
    }
    if site.first_pass {
        site.first_pass = false;
        site.sweep(&cfg.github_repo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        assert_eq!(Esc("a<b>&\"c'").to_string(), "a&lt;b&gt;&amp;&quot;c&#39;");
        assert_eq!(Href("/x/tree/a b+c%/d").to_string(), "/x/tree/a%20b%2Bc%25/d");
        assert_eq!(took(59), "59s");
        assert_eq!(took(312), "5m 12s");
        assert_eq!(took(7300), "2h 1m");
        assert_eq!(when(1796081207), "2026-11-30 23:26 UTC");
        assert_eq!(
            short_name("py-setuptools@83.0.0 /5ksylb6wgffwacf4sutwv6loaib2kt72 Build Systems"),
            "py-setuptools@83.0.0 /5ksylb6 Build Systems"
        );
        assert_eq!(short_name("e4s-generate"), "e4s-generate");
        assert_eq!(short_name("a /short b"), "a /short b");
        assert_eq!(when_short(1796081207), "11-30 23:26");
        assert_eq!([ago(59), ago(60), ago(3599), ago(3600)], ["now", "1m ago", "59m ago", "1h ago"]);
        assert_eq!([ago(86399), ago(86400), ago(6 * 86400 + 80000)], ["23h ago", "1d ago", "6d ago"]);
        assert_eq!(clip_list(&["e4s", "hep"], 40), "e4s, hep");
        assert_eq!(clip_list(&["developer-tools-x86_64_v3-linux-gnu", "e4s-oneapi", "hep"], 40), "developer-tools-x86_64_v3-linux-gnu, +2");
        assert_eq!(clip_list(&[], 40), "");
    }

    fn cfg() -> Config {
        Config {
            out_dir: "www".into(),
            state_file: None,
            gitlab_url: "https://gitlab.example".into(),
            project: "grp/proj".into(),
            token: None,
            github_repo: "org/repo".into(),
            github_token: None,
            retention: 7 * 86400,
            poll: 20,
            refresh: 300,
            gap: std::time::Duration::ZERO,
            excerpt: 4096,
            hook_secret: None,
            hook_listen: String::new(),
        }
    }

    use crate::state::Info;

    fn state() -> State {
        use crate::state::Bridge;
        let info = |id, ref_: &str, status: &str, updated| Info {
            id,
            ref_: ref_.into(),
            sha: "a".repeat(40),
            status: status.into(),
            source: "push".into(),
            created: 1796081207,
            updated,
        };
        let job = |id, name: &str, allow_failure, reason: &str| Job {
            id,
            name: name.into(),
            stage: "stage-1".into(),
            allow_failure,
            reason: reason.into(),
        };
        let mut st = State::default();
        st.apply_parent(info(5, "pr7_feat/x", "failed", 1796081000));
        st.apply_parent(info(10, "pr7_feat/x", "failed", 1796081519));
        st.apply_parent(info(11, "develop", "running", 1796081519));
        st.apply_parent(info(12, "pr8_old", "success", 1796081519 - 2 * 86400));
        st.apply_parent(info(13, "pr9_wip", "running", 1796081519));
        st.apply_bridges(
            13,
            vec![
                Bridge { id: 7, name: "e4s-build".into(), status: "failed".into(), downstream: Some((30, "failed".into(), 1, 2)) },
                Bridge { id: 8, name: "hep-build".into(), status: "running".into(), downstream: Some((31, "running".into(), 1, 2)) },
                Bridge { id: 9, name: "ml-build".into(), status: "created".into(), downstream: None },
            ],
        );
        st.apply_counts(13, 0, vec![(30, 10, 10, 0), (31, 90, 20, 0)]);
        st.pipelines.get_mut(&13).unwrap().jobs_dirty = false;
        st.set_label(7, "alice:feat/x".into());
        st.set_label(8, "mallory:unrelated".into());
        st.apply_commit(10, Some("b".repeat(40)));
        let bridge = |id, name: &str, status: &str, child| Bridge {
            id,
            name: name.into(),
            status: status.into(),
            downstream: child,
        };
        st.apply_bridges(
            10,
            vec![
                bridge(1, "e4s-build", "failed", Some((20, "failed".to_string(), 1, 2))),
                bridge(2, "hep-build", "success", Some((21, "success".to_string(), 1, 2))),
                bridge(3, "ml-build", "skipped", None),
            ],
        );
        st.apply_jobs(10, None, vec![], false);
        st.apply_jobs(
            10,
            Some(20),
            vec![
                job(101, "zlib@1.3 /5ksylb6wgffwacf4sutwv6loaib2kt72 E4S", false, "script_failure"),
                job(102, "hdf5@1.14 /abcdefghijklmnopqrstuvwxyz234567 E4S", false, "runner_system_failure"),
                job(103, "wait-for-<jobs>", true, "job_execution_timeout"),
            ],
            false,
        );
        st.apply_counts(10, 0, vec![(20, 40, 40, 3), (21, 2, 2, 0)]);
        for id in [5, 10, 11, 12] {
            let p = st.pipelines.get_mut(&id).unwrap();
            (p.commit_dirty, p.bridges_dirty, p.jobs_dirty) = (false, false, false);
        }
        for c in st.pipelines.get_mut(&10).unwrap().stacks.iter_mut().filter_map(|s| s.child.as_mut()) {
            c.jobs_dirty = false;
        }
        st
    }

    #[test]
    fn text_pages() {
        let (cfg, mut st) = (cfg(), state());
        st.set_excerpt(102, false);
        let pipes: Vec<&Pipeline> = st.pipelines.values().rev().filter(|p| p.ref_ == "pr7_feat/x").collect();
        assert_eq!(
            ref_text(&st, &cfg, &Elsewhere::new(&st), "pr7_feat/x", &pipes),
            "org/repo #7 (alice:feat/x) GitLab CI\n\
             pipeline 10 failed, commit bbbbbbbbbb (CI merge commit aaaaaaaaaa), \
             created 2026-11-30 23:26 UTC, last change 2026-11-30 23:31 UTC, took 5m 12s\n\
             2 failed jobs:\n\
             e4s:\n\
             \x20 102 hdf5@1.14 /abcdefg E4S [runner_system_failure] (no log excerpt)\n\
             \x20 101 zlib@1.3 /5ksylb6 E4S (log excerpt not fetched yet)\n\
             1 more failed job allowed to fail, not listed\n\
             stacks: 1 failed (e4s), 1 success, 1 skipped\n\
             older pipelines:\n\
             \x20 5 failed, 2026-11-30 23:23 UTC\n\
             end of a job's log: /org/repo/job/<id>.txt\n\
             full log: https://gitlab.example/grp/proj/-/jobs/<id>/raw\n"
        );
        assert_eq!(
            index_text(&st, &cfg, 1796081600),
            "org/repo GitLab CI: latest pipeline of every branch, last 7 days\n\
             failed jobs of a pull request: /org/repo/pull/<number>\n\
             \nrunning:\n#9 wip: running 30/100+ jobs, failed stacks: e4s\ndevelop: running\n\
             \nfinished in the last 24 hours:\n#7 alice:feat/x: failed, 2 failed jobs, failed stacks: e4s\n\
             \nolder:\n#8 old: success\n"
        );
    }

    /// Test fixture with an active pipeline and a job failing on multiple refs.
    fn busy_state() -> State {
        use crate::state::{Bridge, Waiting};
        let mut st = state();
        let zlib = |id| Job {
            id,
            name: "zlib@1.3 /5ksylb6wgffwacf4sutwv6loaib2kt72 E4S".into(),
            stage: "stage-1".into(),
            allow_failure: false,
            reason: "script_failure".into(),
        };
        st.apply_jobs(13, Some(30), vec![zlib(201)], false);
        let at = 1796081207;
        let run = |id, name: &str, ago| Running { id, name: name.into(), started: at - ago, tags: String::new() };
        let queued = |id, name: &str, ago| Queued { id, name: name.into(), since: at - ago };
        st.apply_active(
            13,
            at,
            Active::default(),
            vec![(
                31,
                Active {
                    running: vec![run(301, "llvm@21.1.0 /abcdefghijklmnopqrstuvwxyz234567 HEP", 8040), run(302, "root@6.36 /x HEP", 75)],
                    running_total: 14,
                    partial: true,
                    pending: 7,
                    pending_since: at - 1563,
                    waiting: vec![
                        Waiting {
                            tags: "aarch64 medium spack".into(),
                            jobs: 2,
                            since: at - 300,
                            started: vec![],
                            listed: vec![queued(501, "py-a@1 /aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEP", 300), queued(502, "py-b@2 /b HEP", 120)],
                        },
                        Waiting { tags: "huge spack".into(), started: vec![5], ..Waiting::default() },
                        Waiting {
                            tags: "medium spack x86_64_v3".into(),
                            jobs: 4,
                            since: at - 1563,
                            started: vec![20, 40, 600, 900],
                            listed: vec![queued(503, "cmake@4 /c HEP", 1563)],
                        },
                    ],
                },
            )],
        );
        // An older, finished pipeline of develop; its newest one is still running.
        st.apply_parent(develop_9());
        st.apply_bridges(
            9,
            vec![Bridge { id: 4, name: "e4s-build".into(), status: "failed".into(), downstream: Some((19, "failed".into(), 1, 2)) }],
        );
        st.apply_jobs(9, Some(19), vec![zlib(91)], false);
        st
    }

    fn develop_9() -> Info {
        Info {
            id: 9,
            ref_: "develop".into(),
            sha: "c".repeat(40),
            status: "failed".into(),
            source: "push".into(),
            created: 1796080000,
            updated: 1796081000,
        }
    }

    #[test]
    fn failing_elsewhere() {
        let (cfg, mut st) = (cfg(), busy_state());
        let pr7: Vec<&Pipeline> = st.pipelines.values().rev().filter(|p| p.ref_ == "pr7_feat/x").collect();
        let also = Elsewhere::new(&st);
        let page = ref_page(&st, &cfg, &also, "pr7_feat/x", &pr7);
        // zlib fails on develop and in #9 too; hdf5 only here.
        assert!(page.contains("<th>Reason</th><th title=\"Other branches and pull requests whose latest pipeline fails the same job\">Also fails in</th><th>Log</th>"));
        assert!(page.contains(
            "<td>script_failure</td><td title=\"develop, #9\"><a href=\"/org/repo/tree/develop\">develop</a>, \
             <a href=\"/org/repo/pull/9\">#9</a></td><td><a href=\"https://gitlab.example/grp/proj/-/jobs/101/raw\">full</a>"
        ));
        assert!(page.contains("<td>runner_system_failure</td><td title=\"\"></td><td>"));
        let text = ref_text(&st, &cfg, &also, "pr7_feat/x", &pr7);
        assert!(text.contains("  101 zlib@1.3 /5ksylb6 E4S (log excerpt not fetched yet) (also fails in develop, #9)\n"));
        assert!(text.contains("  102 hdf5@1.14 /abcdefg E4S [runner_system_failure] (log excerpt not fetched yet)\n"));
        let pr9: Vec<&Pipeline> = st.pipelines.values().filter(|p| p.ref_ == "pr9_wip").collect();
        assert!(ref_page(&st, &cfg, &also, "pr9_wip", &pr9).contains("<td title=\"develop, #7\">"));
        assert_eq!(also_text(&[Origin::Branch("develop"), origin("pr9_a"), origin("pr8_b"), origin("pr7_c")], 2), "develop, #9, +2");
        // Pages of #7 and develop depend on what happens in #9.
        let views = also.views(&st);
        assert_eq!(views.len(), 3);

        // A newer pipeline of develop that passed: no longer failing there.
        let mut fixed = develop_9();
        (fixed.id, fixed.status) = (14, "success".into());
        st.apply_parent(fixed);
        let pr7: Vec<&Pipeline> = st.pipelines.values().rev().filter(|p| p.ref_ == "pr7_feat/x").collect();
        let also = Elsewhere::new(&st);
        assert!(ref_page(&st, &cfg, &also, "pr7_feat/x", &pr7).contains("<td title=\"#9\"><a href=\"/org/repo/pull/9\">#9</a></td>"));
        assert_ne!(also.views(&st).get("pr7_feat/x"), views.get("pr7_feat/x"));

        // Omit the "Also fails in" column when no job fails on other refs.
        st.apply_jobs(13, Some(30), vec![], false);
        let pr7: Vec<&Pipeline> = st.pipelines.values().rev().filter(|p| p.ref_ == "pr7_feat/x").collect();
        let also = Elsewhere::new(&st);
        assert!(!ref_page(&st, &cfg, &also, "pr7_feat/x", &pr7).contains("Also fails in"));
        // The page of the old develop pipeline still points at #7.
        assert_eq!(also.views(&st).keys().collect::<Vec<_>>(), ["develop"]);
    }

    #[test]
    fn floor() {
        use serde_json::json;
        let (cfg, st) = (cfg(), busy_state());
        let v: serde_json::Value = serde_json::from_str(&floor_json(&st, &cfg, &Elsewhere::new(&st), 1796081600)).unwrap();
        assert_eq!((&v["repo"], &v["job"]), (&json!("org/repo"), &json!("https://gitlab.example/grp/proj/-/jobs/")));
        // The pools: every set of tags with a job, and what is known of its runners. The running
        // jobs here have no tags, and the most that ran at once is the two that were listed.
        assert_eq!(
            v["pools"],
            json!([
                { "tags": "", "peak": 2, "wait": null, "waited": 0 },
                { "tags": "aarch64 medium spack", "peak": 0, "wait": null, "waited": 0 },
                { "tags": "huge spack", "peak": 0, "wait": 5, "waited": 1 },
                { "tags": "medium spack x86_64_v3", "peak": 0, "wait": 320, "waited": 4 },
            ])
        );
        // Only the running pipelines that have been looked at, with the stacks that have a child.
        let pipes = v["pipelines"].as_array().unwrap();
        let names: Vec<&str> = pipes.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["#9 wip"]);
        let p = &pipes[0];
        assert_eq!((&p["id"], &p["url"], &p["at"]), (&json!(13), &json!("/org/repo/pull/9"), &json!(1796081207)));
        let hep = p["stacks"].as_array().unwrap().iter().find(|s| s["name"] == "hep").unwrap();
        assert_eq!((&hep["total"], &hep["done"], &hep["running"], &hep["pending"]), (&json!(90), &json!(20), &json!(14), &json!(7)));
        // Jobs name their pool by its place in the list, and have short names.
        assert_eq!(hep["run"][0], json!([301, "llvm@21.1.0 /abcdefg HEP", 1796081207 - 8040, 0, 0, 0]));
        assert_eq!(hep["wait"][0], json!([501, "py-a@1 /aaaaaaa HEP", 1796081207 - 300, 1, 0]));
        assert_eq!(hep["wait"][2], json!([503, "cmake@4 /c HEP", 1796081207 - 1563, 3, 0]));
        let e4s = p["stacks"].as_array().unwrap().iter().find(|s| s["name"] == "e4s").unwrap();
        // The failed job also fails in `develop` and in another pull request, which is said.
        assert_eq!(e4s["fail"], json!([[201, "zlib@1.3 /5ksylb6 E4S", "script_failure", 0, "develop, #7"]]));
        // A pipeline that has just ended is no longer on the floor, but is named with how it ended.
        let mut st = st;
        let ended = Info {
            id: 13,
            ref_: "pr9_wip".into(),
            sha: "a".repeat(40),
            status: "failed".into(),
            source: "push".into(),
            created: 1796081207,
            updated: 1796081550,
        };
        st.apply_parent(ended);
        let v: serde_json::Value = serde_json::from_str(&floor_json(&st, &cfg, &Elsewhere::new(&st), 1796081600)).unwrap();
        assert_eq!((&v["pipelines"], &v["gone"]), (&json!([]), &json!([{ "id": 13, "status": "failed" }])));
        let v: serde_json::Value = serde_json::from_str(&floor_json(&st, &cfg, &Elsewhere::new(&st), 1796081600 + 900)).unwrap();
        assert_eq!(v["gone"], json!([]));
        // The page itself is the same everywhere and reads that file.
        assert!(FLOOR_HTML.contains("const DATA = 'floor.json';") && FLOOR_DATA == "floor.json");
        assert!(index(&st, &cfg, 1796081600).contains(" · <a href=\"/floor.html\">3D floor</a>"));
        // Also when there is nothing else to link to.
        assert!(index(&State::default(), &cfg, 1796081600).contains("<p><a href=\"/floor.html\">3D floor</a></p>"));
    }

    #[test]
    fn running_jobs() {
        use crate::state::Waiting;
        let (cfg, mut st) = (cfg(), busy_state());
        let pr9 = |st: &State| ref_page(st, &cfg, &Elsewhere::new(st), "pr9_wip", &[&st.pipelines[&13]]);
        let page = pr9(&st);
        assert!(page.contains(
            "<h2>Running jobs</h2>\n<p class=\"sub\">As of 2026-11-30 23:26 UTC: 14 jobs running, \
             7 <abbr title=\"Ready to run, but no runner has picked the job up yet\">waiting for a runner</abbr> \
             (longest: 26m 3s).</p>\n"
        ));
        // Longest-running first, with the start time on hover. No earlier run is known, so no usual time.
        assert!(page.contains(
            "<tr><th>Stack</th><th>Job</th><th>Running for</th><th><abbr title=\"Median run time of earlier runs \
             of this package in the same stack. A rough estimate, as those runs may be other versions or variants.\">\
             Usually</abbr></th></tr>\n\
             <tr><td title=\"hep\">hep</td><td title=\"llvm@21.1.0 /abcdefghijklmnopqrstuvwxyz234567 HEP\">\
             <a href=\"https://gitlab.example/grp/proj/-/jobs/301\"><code>llvm@21.1.0 /abcdefg HEP</code></a></td>\
             <td class=\"num\" title=\"started 2026-11-30 21:12 UTC\">2h 14m</td><td class=\"num\"></td></tr>\n\
             <tr><td title=\"hep\">hep</td><td title=\"root@6.36 /x HEP\">"
        ));
        assert!(page.contains("<p class=\"sub\">These are the longest-running; 12 more running jobs are not listed.</p>"));
        // The stacks say where the jobs are.
        assert!(page.contains("<th>Jobs</th><th>Running</th><th title=\"Jobs waiting for a runner\">Waiting</th><th>Failed jobs</th>"));
        assert!(page.contains("<td class=\"num\">90</td><td class=\"num\">14</td><td class=\"num\">7</td><td class=\"num\"></td></tr>"));
        assert!(page.contains("<td class=\"num\">10</td><td class=\"num\"></td><td class=\"num\"></td><td class=\"num\">1</td></tr>"));
        let text = ref_text(&st, &cfg, &Elsewhere::new(&st), "pr9_wip", &[&st.pipelines[&13]]);
        assert!(text.ends_with(
            "stacks: 1 failed (e4s), 1 running, 1 created\n\
             14 jobs running, 7 waiting for a runner (longest: 26m 3s), as of 2026-11-30 23:26 UTC\n\
             longest-running jobs:\n\
             \x20 hep: 301 llvm@21.1.0 /abcdefg HEP, 2h 14m\n\
             \x20 hep: 302 root@6.36 /x HEP, 1m 15s\n\
             end of a job's log: /org/repo/job/<id>.txt\n\
             full log: https://gitlab.example/grp/proj/-/jobs/<id>/raw\n"
        ));

        // The index page sums active jobs across all running pipelines.
        let html = index(&st, &cfg, 1796081600);
        assert!(html.contains(
            "<h2 id=\"running\">Running (2)</h2>\n<p class=\"sub\">In total: 14 jobs running, \
             7 <abbr title=\"Ready to run, but no runner has picked the job up yet\">waiting for a runner</abbr> \
             (longest: 26m 3s).</p>\n<table class=\"pipes\">\n"
        ));
        assert_eq!(html.matches("In total").count(), 1);
        assert!(index_text(&st, &cfg, 1796081600).contains(
            "\nrunning:\nin total: 14 jobs running, 7 waiting for a runner (longest: 26m 3s)\n#9 wip: "
        ));

        // It also lists the longest-running jobs of all running pipelines, under those pipelines.
        let run = |id, name: &str, ago: i64| Running { id, name: name.into(), started: 1796081500 - ago, tags: String::new() };
        let generate = Active { running: vec![run(401, "e4s-generate", 600)], running_total: 1, ..Active::default() };
        st.apply_active(11, 1796081500, generate, vec![]);
        let html = index(&st, &cfg, 1796081600);
        assert!(html.contains("<p><a href=\"#running\">Running (2)</a> · <a href=\"#jobs\">Longest-running jobs</a> · "));
        // It starts as wide as the pipelines above it, and has the usual time next to the running time.
        assert!(html.contains(
            "</table>\n<h3 id=\"jobs\">Longest-running jobs</h3>\n<table>\n\
             <colgroup><col class=\"status\"><col class=\"time\"><col class=\"pr\"><col><col class=\"stack\">\
             <col class=\"job\"></colgroup>\n\
             <tr><th>Running for</th><th><abbr title=\"Median run time of earlier runs \
             of this package in the same stack. A rough estimate, as those runs may be other versions or variants.\">\
             Usually</abbr></th><th>PR</th><th>Branch</th><th>Stack</th><th>Job</th></tr>\n\
             <tr><td class=\"num\" title=\"started 2026-11-30 21:12 UTC\">2h 14m</td><td class=\"num\"></td>\
             <td class=\"num\"><a href=\"/org/repo/pull/9\">#9</a></td>\
             <td title=\"wip\"><a href=\"/org/repo/pull/9\"><code>wip</code></a></td>\
             <td title=\"hep\">hep</td><td title=\"llvm@21.1.0 /abcdefghijklmnopqrstuvwxyz234567 HEP\">\
             <a href=\"https://gitlab.example/grp/proj/-/jobs/301\"><code>llvm@21.1.0 /abcdefg HEP</code></a></td></tr>\n\
             <tr><td class=\"num\" title=\"started 2026-11-30 23:21 UTC\">10m 0s</td><td class=\"num\"></td><td class=\"num\"></td>\
             <td title=\"develop\"><a href=\"/org/repo/tree/develop\"><code>develop</code></a></td>\
             <td title=\"\"></td><td title=\"e4s-generate\">"
        ));
        assert!(html.contains(">1m 15s</td><td class=\"num\"></td><td class=\"num\"><a href=\"/org/repo/pull/9\">#9</a></td>"));
        // Under those, the jobs that wait for a runner by the tags it needs, the longest wait first.
        assert!(html.contains("· <a href=\"#jobs\">Longest-running jobs</a> · <a href=\"#waiting\">Jobs waiting for a runner</a> · "));
        assert!(html.contains(
            "<code>root@6.36 /x HEP</code></a></td></tr>\n</table>\n<h3 id=\"waiting\">Jobs waiting for a runner</h3>\n<table>\n\
             <colgroup><col class=\"status\"><col class=\"time\"><col class=\"pr\"><col></colgroup>\n\
             <tr><th title=\"Longest wait among jobs needing these tags. Not a queue position: GitLab does not \
             assign jobs in arrival order.\">Waiting for</th>\
             <th><abbr title=\"Median wait of running jobs with these tags that got a runner in the last hour. \
             Jobs still waiting skew high, because jobs that got a runner quickly are already running.\">Usually</abbr></th>\
             <th>Jobs</th><th title=\"Tags a runner must have to pick up these jobs\">Runner tags</th></tr>\n\
             <tr><td class=\"num\">26m 3s</td>\
             <td class=\"num other\" title=\"Median wait of 4 running jobs that got a runner in the last hour\">5m 20s</td>\
             <td class=\"num\">4</td><td><a href=\"/waiting.html#medium-spack-x86_64_v3\"><code>medium spack x86_64_v3</code></a></td></tr>\n\
             <tr><td class=\"num\">5m 0s</td><td class=\"num\"></td><td class=\"num\">2</td>\
             <td><a href=\"/waiting.html#aarch64-medium-spack\"><code>aarch64 medium spack</code></a></td></tr>\n\
             </table>\n<p class=\"sub\">1 more waiting job with unknown tags (GitLab lists at most 100 waiting jobs per stack).</p>\n<h2 id=\"recent\">"
        ));
        // Those rows lead to the jobs themselves, on a page of their own: the same sets of tags in
        // the same order, each with its jobs, their pull request and their pipeline.
        let page = waiting_page(&st, &cfg);
        assert!(page.contains(
            "<h2 id=\"medium-spack-x86_64_v3\"><code>medium spack x86_64_v3</code></h2>\n\
             <p class=\"sub\">4 jobs, longest wait 26m 3s. <abbr title=\"Median wait of running jobs with these tags"
        ));
        assert!(page.contains("\">Usual wait</abbr>: 5m 20s (median of 4 running jobs).</p>\n<table>"));
        assert!(page.contains(
            "<h2 id=\"aarch64-medium-spack\"><code>aarch64 medium spack</code></h2>\n\
             <p class=\"sub\">2 jobs, longest wait 5m 0s.</p>\n<table>\n\
             <colgroup><col class=\"status\"><col class=\"pr\"><col><col class=\"stack\"><col class=\"job\">\
             <col class=\"id\"></colgroup>\n\
             <tr><th>Waiting for</th><th>PR</th><th>Branch</th><th>Stack</th><th>Job</th><th>Pipeline</th></tr>\n\
             <tr><td class=\"num\" title=\"since 2026-11-30 23:21 UTC\">5m 0s</td>\
             <td class=\"num\"><a href=\"/org/repo/pull/9\">#9</a></td>\
             <td title=\"wip\"><a href=\"/org/repo/pull/9\"><code>wip</code></a></td><td title=\"hep\">hep</td>\
             <td title=\"py-a@1 /aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEP\">\
             <a href=\"https://gitlab.example/grp/proj/-/jobs/501\"><code>py-a@1 /aaaaaaa HEP</code></a></td>\
             <td><a href=\"https://gitlab.example/grp/proj/-/pipelines/13\">13</a></td></tr>\n\
             <tr><td class=\"num\" title=\"since 2026-11-30 23:24 UTC\">2m 0s</td>"
        ));
        assert!(page.ends_with(&format!("</table>\n<p class=\"sub\">1 more waiting job with unknown tags (GitLab lists at most 100 waiting jobs per stack).</p>\n{PAGE_END}")));
        assert_eq!(
            waiting_text(&st, &cfg),
            "org/repo GitLab CI: jobs waiting for a runner, by runner tags\n\
             \"usually\" is the median wait of running jobs with the same tags that got a runner in the last hour\n\
             \nmedium spack x86_64_v3: 4 jobs, longest 26m 3s (usually 5m 20s)\n\
             \x20 #9 hep: 503 cmake@4 /c HEP, 26m 3s, pipeline 13\n\
             \naarch64 medium spack: 2 jobs, longest 5m 0s\n\
             \x20 #9 hep: 501 py-a@1 /aaaaaaa HEP, 5m 0s, pipeline 13\n\
             \x20 #9 hep: 502 py-b@2 /b HEP, 2m 0s, pipeline 13\n\
             \n1 more job: tags unknown\n"
        );
        let pipelines = &html[html.find("<colgroup>").unwrap()..];
        assert!(pipelines.starts_with("<colgroup><col class=\"status\"><col class=\"pr\"><col><col class=\"progress\">"));
        assert!(index_text(&st, &cfg, 1796081600).contains(
            "\ndevelop: running\n\nlongest-running jobs:\n#9 hep: 301 llvm@21.1.0 /abcdefg HEP, 2h 14m\n\
             develop parent pipeline: 401 e4s-generate, 10m 0s\n#9 hep: 302 root@6.36 /x HEP, 1m 15s\n\
             \njobs waiting for a runner, by runner tags (full list: /waiting.txt):\n\
             4 jobs, longest 26m 3s (usually 5m 20s): medium spack x86_64_v3\n\
             2 jobs, longest 5m 0s: aarch64 medium spack\n\
             1 more job: tags unknown\n\
             \nfinished in the last 24 hours:\n"
        ));
        st.apply_active(11, 1796081500, Active::default(), vec![]);

        // A job of a pipeline that a newer one replaced: its page is that of the commit.
        let mut newer = develop_9();
        (newer.id, newer.status, newer.sha) = (15, "canceled".into(), "d".repeat(40));
        st.apply_parent(newer);
        st.apply_active(11, 1796081500, Active { running: vec![run(401, "e4s-generate", 600)], running_total: 1, ..Active::default() }, vec![]);
        assert!(index(&st, &cfg, 1796081600).contains(&format!(
            ">10m 0s</td><td class=\"num\"></td><td class=\"num\"></td><td title=\"develop\"><a href=\"/org/repo/commit/{}\"><code>develop</code></a> \
             <span class=\"other\">(earlier pipeline)</span></td><td title=\"\"></td><td title=\"e4s-generate\">",
            "a".repeat(40)
        )));
        assert!(index_text(&st, &cfg, 1796081600)
            .contains("\ndevelop parent pipeline: 401 e4s-generate, 10m 0s (older pipeline 11)\n#9 hep: 302 "));
        st.remove(15);
        st.apply_active(11, 1796081500, Active::default(), vec![]);

        // How long a job usually takes is next to its time: the median of the earlier runs of its package
        // in its stack, dimmed, as it is not a time of this job.
        let runs = |took: &[(u64, u32)]| crate::state::Runs { last: 1796081000, took: took.to_vec() };
        // Two runs do not say what is usual, which takes as many as marking a job does.
        let pr9_text = |st: &State| ref_text(st, &cfg, &Elsewhere::new(st), "pr9_wip", &[&st.pipelines[&13]]);
        st.durations.insert("hep root".into(), runs(&[(1, 400), (2, 500)]));
        st.durations.insert("hep llvm".into(), runs(&[(1, 3000), (2, 4000)]));
        let (page, html) = (pr9(&st), index(&st, &cfg, 1796081600));
        assert!(!page.contains("package in this stack") && !html.contains("package in this stack"));
        assert!(!pr9_text(&st).contains("usually") && !index_text(&st, &cfg, 1796081600).contains("HEP, 1m 15s (usually"));
        st.durations.get_mut("hep root").unwrap().took.push((3, 600));
        let usually = ">1m 15s</td><td class=\"num other\" title=\"Median of 3 earlier runs of this package in this stack\">8m 20s</td>";
        let (page, html) = (pr9(&st), index(&st, &cfg, 1796081600));
        assert!(page.contains(usually) && html.contains(usually));
        assert!(!page.contains("longer than usual") && page.contains(">2h 14m</td><td class=\"num\"></td>"), "llvm has two runs");
        let note = "302 root@6.36 /x HEP, 1m 15s (usually 8m 20s)\n";
        assert!(pr9_text(&st).contains(note) && index_text(&st, &cfg, 1796081600).contains(note));

        // A job that runs clearly longer than that gets a mark as well.
        st.durations.insert("hep llvm".into(), runs(&[(1, 3000), (2, 4000), (3, 3600)]));
        let mark = "<td class=\"num\" title=\"started 2026-11-30 21:12 UTC\"><abbr class=\"slow\" title=\"Running much longer \
                    than usual: 3 earlier runs of this package in this stack took 1h 0m (median). It may be stuck, \
                    though those runs can be other versions or variants.\">!</abbr> 2h 14m</td>\
                    <td class=\"num other\" title=\"Median of 3 earlier runs of this package in this stack\">1h 0m</td>";
        let (page, html) = (pr9(&st), index(&st, &cfg, 1796081600));
        assert!(page.contains(mark) && html.contains(mark));
        assert_eq!(page.matches("title=\"Running much longer").count(), 1, "root does not run longer than before");
        let note = "llvm@21.1.0 /abcdefg HEP, 2h 14m (!, usually 1h 0m)\n";
        assert!(pr9_text(&st).contains(note) && index_text(&st, &cfg, 1796081600).contains(note));
        // One run that took as long does not take the mark away, a higher median does.
        st.durations.get_mut("hep llvm").unwrap().took.extend([(4, 9000), (5, 3100)]);
        assert!(pr9(&st).contains("longer than usual: 5 earlier runs of this package in this stack took 1h 0m (median)."));
        st.durations.get_mut("hep llvm").unwrap().took.extend([(6, 8000), (7, 8500)]);
        assert!(!pr9(&st).contains("longer than usual") && !index_text(&st, &cfg, 1796081600).contains("(!"));
        assert!(pr9_text(&st).contains("HEP, 2h 14m (usually 1h 6m)\n"));

        // Nothing running, some waiting: the pipeline is held up by runners.
        let none = Waiting { jobs: 3, ..Waiting::default() };
        let waiting = Active { pending: 3, waiting: vec![none], ..Active::default() };
        st.apply_active(13, 1796081207, Active::default(), vec![(31, waiting)]);
        let page = pr9(&st);
        assert!(page.contains("UTC: no job running, 3 <abbr title=") && page.contains("</abbr>.</p>\n<h2>Stacks</h2>"));
        // Jobs that need no tag are listed as such, and all are, so nothing is said of others.
        let row = "<tr><td class=\"num\"></td><td class=\"num\"></td><td class=\"num\">3</td>\
                   <td><a href=\"/waiting.html#none\"><span class=\"other\">none</span></a></td></tr>\n</table>\n<h2 ";
        assert!(index(&st, &cfg, 1796081600).contains(row));
        assert!(index_text(&st, &cfg, 1796081600).contains("txt):\n3 jobs: no tags\n\nfinished"));
        // Jobs that wait without any of them being listed are not said to be none.
        st.apply_active(13, 1796081207, Active::default(), vec![(31, Active { pending: 3, ..Active::default() })]);
        let page = waiting_page(&st, &cfg);
        assert!(page.contains("</h1>\n<p class=\"sub\">3 more waiting jobs with unknown tags (GitLab lists at most"));
        assert!(waiting_text(&st, &cfg).ends_with("last hour\n\n3 more jobs: tags unknown\n"));
        st.apply_active(13, 1796081207, Active::default(), vec![(31, Active::default())]);
        assert!(pr9(&st).contains("UTC: no job running or waiting for a runner.</p>"));
        let html = index(&st, &cfg, 1796081600);
        assert!(html.contains(">In total: no job running or waiting for a runner.</p>"));
        assert!(!html.contains("Longest-running") && !index_text(&st, &cfg, 1796081600).contains("longest-running"));
        assert!(!html.contains("Jobs waiting") && !index_text(&st, &cfg, 1796081600).contains("jobs waiting"));
        assert!(waiting_page(&st, &cfg).contains("</h1>\n<p>No jobs waiting for a runner.</p>\n<footer"));
        assert!(waiting_text(&st, &cfg).ends_with("last hour\n\nno jobs waiting for a runner\n"));

        // Finished pipelines do not show running-job sections or columns.
        let finished: Vec<&Pipeline> = st.pipelines.values().rev().filter(|p| p.ref_ == "pr7_feat/x").collect();
        let page = ref_page(&st, &cfg, &Elsewhere::new(&st), "pr7_feat/x", &finished);
        assert!(!page.contains("Running jobs") && !page.contains("<th>Waiting</th>"));
    }

    #[test]
    fn html_pages() {
        let (cfg, mut st) = (cfg(), state());
        st.set_excerpt(101, true);
        let html = index(&st, &cfg, 1796081600);
        // No introduction, and no total before a pipeline's jobs were read.
        assert!(html.contains("<h1>GitLab CI status: org/repo</h1>\n<p><a href=\"#running\">Running (2)</a>"));
        assert!(html.contains("<h2 id=\"running\">Running (2)</h2>\n<table class=\"pipes\">"));
        for ((title, anchor), n) in SECTIONS.iter().zip(ANCHORS).zip([2, 1, 1]) {
            assert!(html.contains(&format!("<h2 id=\"{anchor}\">{title} ({n})</h2>")), "{title}");
            assert!(html.contains(&format!("<a href=\"#{anchor}\">{title} ({n})</a>")), "{title}");
        }
        assert!(html.contains(
            "<tr><td class=\"failed\">✗ failed</td>\
             <td class=\"num\"><a href=\"/org/repo/pull/7\">#7</a></td>\
             <td title=\"alice:feat/x\"><a href=\"/org/repo/pull/7\"><code>alice:feat/x</code></a></td>\
             <td class=\"num\">42</td><td class=\"num\">2</td><td title=\"e4s\">e4s</td>\
             <td title=\"2026-11-30 23:31 UTC\">1m ago</td>"
        ));
        assert!(html.contains(
            "<td class=\"running\" title=\"running, no failures so far\">● passing</td><td class=\"num\"></td>\
             <td title=\"develop\"><a href=\"/org/repo/tree/develop\"><code>develop</code></a></td>\
             <td></td><td class=\"num\"></td>"
        ));
        // Every table has the same columns, so widths line up across sections.
        let headers: Vec<&str> = html.lines().filter(|l| l.starts_with("<tr><th>")).collect();
        assert_eq!(headers.len(), 3);
        assert!(headers[0].starts_with("<tr><th>Status</th><th>PR</th><th>Branch</th><th>Progress</th><th>Jobs</th>"));
        assert!(headers[1] == headers[2] && headers[0].replace("<th>Progress</th>", "") == headers[1]);
        // Running: failing or passing so far, and done/total jobs for progress and size.
        assert!(html.contains("<td class=\"failed\" title=\"running, with failed jobs\">✗ failing</td>"));
        assert!(
            html.contains(
                "<td title=\"30 of at least 100 jobs done so far; 1 stack is still being generated, so more will come\">\
                 <span class=\"bar bad prelim\"><span style=\"width:30%\"></span></span><span class=\"pct\">30%</span></td>\
                 <td class=\"num\">≥ 100</td>"
            ),
            "total still growing"
        );
        assert_eq!(
            progress_cell(Some((1020, 5642)), true, 0),
            "<td title=\"1,020 of 5,642 jobs done\"><span class=\"bar bad\"><span style=\"width:18%\"></span></span>\
             <span class=\"pct\">18%</span></td>"
        );
        assert_eq!(jobs_cell(Some((1020, 5642)), 0), "<td class=\"num\">5,642</td>");
        assert_eq!(progress_cell(None, false, 0), "<td></td>");
        assert_eq!(
            progress_cell(None, false, 2),
            "<td class=\"other\" title=\"2 stacks are still being generated\">generating</td>"
        );
        assert_eq!((thousands(7), thousands(1000), thousands(1234567)), ("7".into(), "1,000".into(), "1,234,567".into()));
        let wip: Vec<&Pipeline> = st.pipelines.values().filter(|p| p.ref_ == "pr9_wip").collect();
        let also = Elsewhere::new(&st);
        let page = ref_page(&st, &cfg, &also, "pr9_wip", &wip);
        assert!(page.contains(
            "<tr><th scope=\"row\">Jobs</th><td>30 of 100 done so far (30%); more will come, \
             as 1 of 3 stacks is still being generated</td></tr>"
        ));
        assert!(page.contains("<p class=\"sub\">1 not started yet</p>"));
        assert!(page.contains(
            "<td class=\"running\">● running</td><td title=\"20 of 90 jobs done\"><span class=\"bar\">\
             <span style=\"width:22%\"></span></span><span class=\"pct\">22%</span></td><td class=\"num\">90</td>"
        ));
        // Once the jobs of the parent are known, the stack that is still to come
        // has a row with what the job that generates its jobs does.
        {
            let mut st: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
            st.reindex();
            let at = 1796081500;
            let ml = Running { id: 401, name: "ml-generate".into(), started: at - 300, tags: "x86_64".into() };
            st.apply_active(13, at, Active { running: vec![ml], running_total: 1, ..Active::default() }, vec![]);
            let wip: Vec<&Pipeline> = st.pipelines.values().filter(|p| p.ref_ == "pr9_wip").collect();
            let page = ref_page(&st, &cfg, &Elsewhere::new(&st), "pr9_wip", &wip);
            assert!(page.contains(
                "<tr><td>ml</td><td class=\"running\" title=\"Its jobs are being generated, since 2026-11-30 23:26 UTC\">\
                 ● generating for 5m 0s</td><td></td><td class=\"num\"></td><td class=\"num\">1</td><td class=\"num\"></td>\
                 <td class=\"num\"></td></tr>"
            ));
            assert!(!page.contains("not started yet"), "the stack is in the table, not counted below it");
            let text = ref_text(&st, &cfg, &Elsewhere::new(&st), "pr9_wip", &wip);
            assert!(text.contains("\njobs being generated: ml (for 5m 0s)\n"), "{text}");
            let queued = Queued { id: 401, name: "ml-generate".into(), since: at - 1500 };
            let wait = crate::state::Waiting { tags: "x86_64-win".into(), jobs: 1, since: at - 1500, listed: vec![queued], ..Default::default() };
            st.apply_active(13, at, Active { pending: 1, pending_since: at - 1500, waiting: vec![wait], ..Active::default() }, vec![]);
            let wip: Vec<&Pipeline> = st.pipelines.values().filter(|p| p.ref_ == "pr9_wip").collect();
            let page = ref_page(&st, &cfg, &Elsewhere::new(&st), "pr9_wip", &wip);
            assert!(page.contains(
                "<tr><td>ml</td><td class=\"other\" title=\"The job that generates its jobs waits for a runner\">\
                 ○ waiting for 25m 0s</td><td></td><td class=\"num\"></td><td class=\"num\"></td><td class=\"num\">1</td>"
            ));
            let floor: serde_json::Value = serde_json::from_str(&floor_json(&st, &cfg, &Elsewhere::new(&st), at)).unwrap();
            let wip = floor["pipelines"].as_array().unwrap().iter().find(|p| p["id"] == 13).unwrap();
            assert_eq!(wip["generating"], serde_json::json!([["ml", "wait", at - 1500]]));
        }
        assert_eq!(html.matches("<colgroup>").count(), 3);
        let pipes: Vec<&Pipeline> = st.pipelines.values().rev().filter(|p| p.ref_ == "pr7_feat/x").collect();
        let page = ref_page(&st, &cfg, &also, "pr7_feat/x", &pipes);
        assert!(page.contains("<tr><th scope=\"row\">Branch</th><td><code>alice:feat/x</code></td></tr>"));
        assert!(page.contains("<tr><th scope=\"row\">Status</th><td class=\"failed\">✗ failed</td></tr>"));
        assert!(page.contains(
            "<tr><th scope=\"row\">Failed jobs</th><td><span class=\"failed\">2</span>, and 1 allowed to fail</td></tr>"
        ));
        assert!(page.contains("(took 5m 12s)</td></tr>"));
        assert!(page.contains("<tr><th scope=\"row\">Jobs</th><td>42</td></tr>"), "size of a finished pipeline");
        // Only the failed stack gets a row; the others are counted.
        assert!(page.contains(
            "<tr><td><a href=\"https://gitlab.example/grp/proj/-/pipelines/20\">e4s</a></td>\
             <td class=\"failed\">✗ failed</td><td></td><td class=\"num\">40</td><td class=\"num\">2</td></tr>"
        ));
        assert!(page.contains("<p class=\"sub\">1 passed · 1 skipped</p>") && !page.contains(">hep<"));
        // The superseded pipeline is a row linking to its commit page.
        assert!(page.contains(&format!(
            "<tr><td><a href=\"https://gitlab.example/grp/proj/-/pipelines/5\">5</a></td>\
             <td class=\"failed\">✗ failed</td><td><a href=\"/org/repo/commit/{}\"><code>aaaaaaaaaa</code></a></td>\
             <td>11-30 23:23</td><td class=\"num\"></td></tr>",
            "a".repeat(40)
        )));
        // The log cell: the excerpt on this site if there is one, and GitLab's full log.
        assert!(page.contains(
            "<td><a href=\"/org/repo/job/101.txt\">excerpt</a> · \
             <a href=\"https://gitlab.example/grp/proj/-/jobs/101/raw\">full</a></td></tr>"
        ));
        assert!(page.contains("<td><a href=\"https://gitlab.example/grp/proj/-/jobs/102/raw\">full</a></td></tr>"));
        assert!(page.ends_with(PAGE_END) && html.ends_with(PAGE_END));
        assert_eq!(html.matches("<script").count(), 1, "the footer's fetch is the only script");
        assert!(!html.contains("<iframe"));
        assert!(page.contains("<link rel=\"alternate\" type=\"text/plain\" href=\"/org/repo/pull/7.txt\">"));
        assert!(page.contains("<code>wait-for-&lt;jobs&gt;</code>"), "job names are escaped");
        assert!(page.contains("<title>#7 · org/repo GitLab CI</title>"));
        assert!(page.contains("fill='%23cf222e'"), "tab icon shows the status");
        assert!(page.contains("title=\"zlib@1.3 /5ksylb6wgffwacf4sutwv6loaib2kt72 E4S\""), "full name on hover");
        let commit = commit_page(&st, &cfg, &also, &"b".repeat(40), &pipes[..1]);
        assert!(commit.contains(
            "<tr><th scope=\"row\">Pull request</th><td><a href=\"/org/repo/pull/7\">#7</a> <code>alice:feat/x</code></td></tr>"
        ));
    }
}
