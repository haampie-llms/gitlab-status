//! gitlab-status: mirrors the status of a GitLab project's recent pipelines
//! into static HTML files, so that "which jobs failed for my PR" is one small
//! file served by nginx instead of a dozen slow GitLab pages.

mod excerpt;
mod github;
mod gitlab;
mod hook;
mod render;
mod state;
mod time;

use serde::{Deserialize, Serialize};
use state::State;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const HELP: &str = "\
gitlab-status: static status pages for a GitLab project's pipelines.

Configuration is read from environment variables:

  OUT_DIR          directory to write the site to                 [./www]
  STATE_FILE       snapshot to resume from after a restart        [none]
  GITLAB_URL       GitLab instance                                [https://gitlab.spack.io]
  GITLAB_PROJECT   project path on GitLab                         [spack/spack-packages]
  GITLAB_TOKEN     API token; not needed for public projects      [none]
  GITHUB_REPO      GitHub repository the PRs are mirrored from    [spack/spack-packages]
  GITHUB_TOKEN     optional; raises GitHub's rate limit for the
                   owner:branch lookups of pull requests          [none]
  RETENTION_DAYS   how far back pipelines are kept                [7]
  POLL_SECS        interval between polls for changed pipelines   [20]
  REFRESH_SECS     how often running pipelines are looked at
                   again (job counts, new failures)               [300]
  REQUEST_GAP_MS   minimum pause between two GitLab requests      [100]
  EXCERPT_BYTES    how much of the end of a failed job's log to
                   keep and show; 0 for none                      [4096]
  WEBHOOK_SECRET   enables the webhook receiver; must match the
                   secret token configured in GitLab              [none]
  WEBHOOK_LISTEN   address of the webhook receiver                [127.0.0.1:8787]
";

pub struct Config {
    pub out_dir: PathBuf,
    pub state_file: Option<PathBuf>,
    pub gitlab_url: String,
    pub project: String,
    pub token: Option<String>,
    pub github_repo: String,
    pub github_token: Option<String>,
    /// Seconds.
    pub retention: i64,
    pub poll: u64,
    pub refresh: i64,
    pub gap: Duration,
    /// Bytes of a failed job's log to keep as an excerpt; 0 for none.
    pub excerpt: usize,
    pub hook_secret: Option<String>,
    pub hook_listen: String,
}

/// A wake-up flag: `notify` is remembered until the next `wait`.
#[derive(Default)]
pub struct Signal {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Signal {
    pub fn notify(&self) {
        *self.flag.lock().unwrap() = true;
        self.cv.notify_one();
    }

    pub fn wait(&self, timeout: Duration) {
        let guard = self.flag.lock().unwrap();
        let (mut guard, _) = self.cv.wait_timeout_while(guard, timeout, |set| !*set).unwrap();
        *guard = false;
    }
}

pub struct Shared {
    pub cfg: Config,
    pub state: Mutex<State>,
    /// Wakes the poller when a webhook queued work.
    pub wake: Signal,
    /// Wakes the renderer when pages may be out of date.
    pub render: Signal,
    pub started: i64,
    pub synced: AtomicI64,
    pub backlog: AtomicUsize,
    pub requests: AtomicU64,
    pub hooks: AtomicU64,
    pub errors: AtomicU64,
    pub last_error: Mutex<String>,
}

pub fn log(msg: &str) {
    eprintln!("{} {msg}", time::iso(time::now()));
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn env_num(name: &str, default: u64) -> u64 {
    match env(name) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| {
            eprintln!("{name} must be a number, got {v:?}");
            std::process::exit(2);
        }),
    }
}

fn config() -> Config {
    let trim = |s: String| s.trim_matches('/').to_string();
    Config {
        out_dir: PathBuf::from(env("OUT_DIR").unwrap_or_else(|| "www".into())),
        state_file: env("STATE_FILE").map(PathBuf::from),
        gitlab_url: env("GITLAB_URL")
            .unwrap_or_else(|| "https://gitlab.spack.io".into())
            .trim_end_matches('/')
            .to_string(),
        project: trim(env("GITLAB_PROJECT").unwrap_or_else(|| "spack/spack-packages".into())),
        token: env("GITLAB_TOKEN"),
        github_repo: trim(env("GITHUB_REPO").unwrap_or_else(|| "spack/spack-packages".into())),
        github_token: env("GITHUB_TOKEN"),
        retention: env_num("RETENTION_DAYS", 7).max(1) as i64 * 86400,
        poll: env_num("POLL_SECS", 20).max(1),
        refresh: env_num("REFRESH_SECS", 300).max(30) as i64,
        gap: Duration::from_millis(env_num("REQUEST_GAP_MS", 100)),
        excerpt: env_num("EXCERPT_BYTES", 4096).min(32 << 10) as usize,
        hook_secret: env("WEBHOOK_SECRET"),
        hook_listen: env("WEBHOOK_LISTEN").unwrap_or_else(|| "127.0.0.1:8787".into()),
    }
}

#[derive(Deserialize)]
struct Snapshot {
    saved_at: i64,
    state: State,
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    saved_at: i64,
    state: &'a State,
}

fn load(cfg: &Config) -> State {
    let mut state = State::default();
    if let Some(path) = &cfg.state_file {
        match std::fs::read(path) {
            Ok(data) => match serde_json::from_slice::<Snapshot>(&data) {
                Ok(snap) => {
                    state = snap.state;
                    state.reindex();
                    state.prune(time::now() - cfg.retention);
                    log(&format!(
                        "resumed {} pipelines from {} (saved {})",
                        state.pipelines.len(),
                        path.display(),
                        time::iso(snap.saved_at)
                    ));
                }
                Err(e) => log(&format!("ignoring unreadable snapshot {}: {e}", path.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log(&format!("cannot read {}: {e}", path.display())),
        }
    }
    if state.wm_children == 0 {
        // Children are discovered through their parents during the backfill;
        // the child listing only has to cover changes from now on.
        state.wm_children = time::now();
    }
    state
}

/// Writes the snapshot once a minute while things change.
fn save_loop(shared: &Shared, path: PathBuf) {
    let mut saved = u64::MAX;
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let data = {
            let st = shared.state.lock().unwrap();
            if st.version == saved {
                continue;
            }
            saved = st.version;
            serde_json::to_vec(&SnapshotRef { saved_at: time::now(), state: &st })
        };
        let tmp = path.with_extension("tmp");
        let res = data
            .map_err(std::io::Error::other)
            .and_then(|data| std::fs::write(&tmp, data))
            .and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = res {
            log(&format!("cannot save {}: {e}", path.display()));
        }
    }
}

fn main() {
    if std::env::args().len() > 1 {
        print!("{HELP}");
        return;
    }
    let cfg = config();
    if let Err(e) = std::fs::create_dir_all(&cfg.out_dir) {
        log(&format!("cannot create {}: {e}", cfg.out_dir.display()));
        std::process::exit(1);
    }
    log(&format!(
        "mirroring {}/{} into {} (poll {}s, refresh {}s, keep {}d)",
        cfg.gitlab_url,
        cfg.project,
        cfg.out_dir.display(),
        cfg.poll,
        cfg.refresh,
        cfg.retention / 86400
    ));
    let mut state = load(&cfg);
    state.want_excerpts = cfg.excerpt > 0;
    let shared = Arc::new(Shared {
        cfg,
        state: Mutex::new(state),
        wake: Signal::default(),
        render: Signal::default(),
        started: time::now(),
        synced: AtomicI64::new(0),
        backlog: AtomicUsize::new(0),
        requests: AtomicU64::new(0),
        hooks: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        last_error: Mutex::new(String::new()),
    });

    {
        let shared = shared.clone();
        std::thread::spawn(move || {
            let mut site = render::Site::new(shared.cfg.out_dir.clone());
            loop {
                render::pass(&shared, &mut site);
                shared.render.wait(Duration::from_secs(3600));
                // Let a burst of changes settle into one pass.
                std::thread::sleep(Duration::from_millis(300));
            }
        });
    }
    if let Some(path) = shared.cfg.state_file.clone() {
        let shared = shared.clone();
        std::thread::spawn(move || save_loop(&shared, path));
    }
    if let Some(secret) = shared.cfg.hook_secret.clone() {
        let listener = hook::bind(&shared.cfg.hook_listen);
        let shared = shared.clone();
        std::thread::spawn(move || hook::serve(shared, listener, secret));
    }
    {
        let shared = shared.clone();
        std::thread::spawn(move || github::run(shared));
    }
    gitlab::Poller::new(shared).run();
}
