//! Fetches GitHub `owner:branch` labels for mirrored pull requests, since
//! mirrored GitLab branch names only include the PR number and branch name.
//!
//! Designed to work within GitHub's unauthenticated rate limit (60 req/hr):
//! bulk backfills fetch 100 PRs per page, small gaps use single-PR lookups,
//! and all results (including 404s) are cached.

use crate::{log, time, Shared};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Maximum number of PR list pages to fetch in one pass (100 PRs per page).
const MAX_PAGES: u32 = 20;

#[derive(Deserialize)]
struct Head {
    label: Option<String>,
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    head: Head,
    updated_at: Option<String>,
}

enum Error {
    NotFound,
    /// Backoff duration in seconds (rate limit or transient network error).
    Wait(u64),
}

struct Client {
    agent: ureq::Agent,
    base: String,
    token: Option<String>,
}

impl Client {
    fn get(&self, path: &str) -> Result<String, Error> {
        std::thread::sleep(Duration::from_secs(1));
        let mut req = self
            .agent
            .get(format!("{}{}", self.base, path))
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = &self.token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let mut resp = req.call().map_err(|e| {
            log(&format!("GitHub: {e}"));
            Error::Wait(300)
        })?;
        let number = |name: &str| -> Option<i64> {
            resp.headers().get(name)?.to_str().ok()?.parse().ok()
        };
        let remaining = number("x-ratelimit-remaining");
        let until_reset = number("x-ratelimit-reset").map_or(600, |t| (t - time::now()).clamp(10, 3700)) as u64;
        match resp.status().as_u16() {
            200 => {
                let body = resp.body_mut().with_config().limit(32 << 20).read_to_string().map_err(|e| {
                    log(&format!("GitHub: {e}"));
                    Error::Wait(300)
                })?;
                if remaining == Some(0) {
                    std::thread::sleep(Duration::from_secs(until_reset));
                }
                Ok(body)
            }
            404 => Err(Error::NotFound),
            403 | 429 => {
                log(&format!("GitHub rate limit reached, continuing in {until_reset}s"));
                Err(Error::Wait(until_reset))
            }
            code => {
                log(&format!("GitHub: HTTP {code}"));
                Err(Error::Wait(300))
            }
        }
    }
}

pub fn run(shared: Arc<Shared>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .http_status_as_error(false)
        .user_agent("gitlab-status")
        .build()
        .into();
    let client = Client {
        agent,
        base: format!("https://api.github.com/repos/{}", shared.cfg.github_repo),
        token: shared.cfg.github_token.clone(),
    };
    loop {
        std::thread::sleep(Duration::from_secs(20));
        let missing = shared.state.lock().unwrap().missing_labels();
        if missing.is_empty() {
            continue;
        }
        if let Err(wait) = lookup(&shared, &client, missing) {
            std::thread::sleep(Duration::from_secs(wait));
        }
    }
}

fn lookup(shared: &Shared, client: &Client, mut missing: BTreeSet<u64>) -> Result<(), u64> {
    let store = |number: u64, label: String| {
        shared.state.lock().unwrap().set_label(number, label);
        shared.render.notify();
    };
    if missing.len() > 3 {
        // Stop paging once updated_at falls outside our retention window.
        let oldest = time::now() - shared.cfg.retention - 86400;
        for page in 1..=MAX_PAGES {
            let path = format!("/pulls?state=all&sort=updated&direction=desc&per_page=100&page={page}");
            let body = match client.get(&path) {
                Ok(body) => body,
                Err(Error::NotFound) => break,
                Err(Error::Wait(secs)) => return Err(secs),
            };
            let pulls: Vec<Pull> = serde_json::from_str(&body).map_err(|e| {
                log(&format!("GitHub: unexpected JSON: {e}"));
                600u64
            })?;
            let last_page = pulls.len() < 100
                || pulls.last().and_then(|p| p.updated_at.as_deref()).and_then(time::parse).map_or(false, |t| t < oldest);
            for pull in pulls {
                if missing.remove(&pull.number) {
                    store(pull.number, pull.head.label.unwrap_or_default());
                }
            }
            if missing.is_empty() || last_page {
                break;
            }
        }
    }
    for number in missing {
        let label = match client.get(&format!("/pulls/{number}")) {
            Ok(body) => serde_json::from_str::<Pull>(&body).ok().and_then(|p| p.head.label).unwrap_or_default(),
            // Cache 404s too (test branches sometimes use non-existent PR numbers).
            Err(Error::NotFound) => String::new(),
            Err(Error::Wait(secs)) => return Err(secs),
        };
        store(number, label);
    }
    Ok(())
}
