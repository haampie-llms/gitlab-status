# gitlab-status

Fast, static status pages for the CI pipelines of a GitLab project.

With parent/child pipelines, finding out which jobs failed for a change means
opening the pipeline on GitLab and then one page per child pipeline.
gitlab-status mirrors the last week of pipelines into small pre-rendered pages
instead: one per pull request, listing the failed jobs of all its child
pipelines together, with a link to each job's log.

It is a single small daemon that polls GitLab and writes static files; nginx
serves them. It was written for [Spack](https://github.com/spack/spack-packages),
whose pull requests are mirrored from GitHub to a GitLab instance for CI, and
the defaults point there.

## Pages

URLs follow GitHub, so replacing `github.com` in a pull request URL with the
host of this site leads to its CI status.

| URL | Shows |
| --- | --- |
| `/` | latest pipeline of every branch (running, finished in the last 24 hours, older) with its size in jobs and what failed |
| `/<owner>/<repo>/pull/<number>` (also `…/files`, `…/checks`) | newest pipeline of a pull request, its failed jobs, what it is busy with while it runs, and earlier pipelines |
| `/<owner>/<repo>/commit/<sha>`, `/<owner>/<repo>/pull/<number>/commits/<sha>` | the same for one commit: the PR head, or the merge commit CI ran on |
| `/<owner>/<repo>/tree/<branch>` | the same for a branch that is not a pull request |
| `/<owner>/<repo>/job/<id>` (also `….txt`) | the end of a failed job's log, where the error usually is; text only |
| `/sync.txt` | one line: time of the last sync and what is still loading |
| `/status.json` | the same with queue length, request and error counters |
| `/llms.txt` | a description of the above for agents |

Every page exists twice: as plain HTML for browsers, and as plain text for
`curl`, scripts and agents. The text is much smaller (a pull request with 37 KB
of HTML is under 1 KB of text). nginx picks by the `Accept` header: HTML if it
contains `text/html`, text otherwise. Appending `.txt` or `.html` to a URL
forces one.

```console
$ curl https://status.example.org/spack/spack-packages/pull/1234
spack/spack-packages #1234 (alice:hdf5-cmake-fix) GitLab CI
pipeline 1960232 running (818/5642 jobs done), commit 070cfebe41 (CI merge commit a841b24a1e), created 2026-11-30 22:51 UTC, last change 2026-11-30 22:52 UTC
3 failed jobs:
hep:
  26040988 cuda@13.4.2 /kuvorya HEP
  26040994 perl-xml-parser@2.59 /hpndkgd HEP
radiuss:
  26043043 cuda@12.9.1 /atjzd5s RADIUSS (also fails in develop, #8009)
stacks: 18 running, 1 pending
43 jobs running, 7 waiting for a runner (longest: 6m 3s), as of 2026-11-30 23:40 UTC
longest-running jobs:
  e4s: 26041377 llvm@21.1.0 /x4vmrnu E4S, 44m 10s
  hep: 26040512 root@6.36.04 /b2kq7ea HEP, 31m 2s
older pipelines:
  1960182 failed, 2026-11-30 22:50 UTC, 10 failed jobs
end of a job's log: /spack/spack-packages/job/<id>.txt
full log: https://gitlab.spack.io/spack/spack-packages/-/jobs/<id>/raw
```

A failed job that **also fails elsewhere** says so: in the newest pipeline of
`develop` or of other pull requests, which usually means the change at hand did
not break it. Job names contain the hash of the spec, so this is the very same
build. While the newest pipeline of a branch is still running, its last
finished one counts too.

A pipeline that is still running lists its **longest-running jobs** (builds of
llvm or paraview take hours) and how many jobs are waiting for a runner, with
the time this was read: a pipeline with nothing running and a queue is held up
by runners, not by a build.

The pages are plain HTML and CSS. They reload themselves once a minute and
follow the system's light or dark mode. The only script is one line that loads
`/sync.txt` into the footer, so the time of the last sync is current without
every page being rewritten at every poll; without JavaScript the footer is a
link to that file.

## How it works

No database and, by default, no listening socket: the daemon only makes HTTPS
requests and writes files.

1. **Poll** (every 20 s). Two list requests ask GitLab which pipelines and which
   child pipelines changed since the last poll.
2. **Detail.** For a pipeline that changed, its trigger jobs are read (which
   stack started which child pipeline), and the failed jobs of pipelines that
   failed.
3. **Progress.** For a running pipeline, one GraphQL query every 5 minutes
   returns the job counts (all, finished, failed) of all its child pipelines.
   That gives the progress shown on the pages, and it tells which child
   pipelines have new failures, so failed jobs are only read again where the
   count changed. The same query returns the jobs that are running, with
   their start time, and those waiting for a runner. GitLab lists at most 100
   of each per child pipeline, so with more than that running in one stack
   the longest-running job may be missed.
4. **Log excerpts.** When nothing else is waiting, the end of each failed
   job's log is fetched once, at most one every two seconds: a range request
   for the last 64 KB. The last lines of a log are usually not the error but
   the output of `after_script` and the artifact upload, so the excerpt is the
   end of the job's script, which the runner marks in the log: 4 KB of it,
   with timestamps and color codes removed, long lines cut in the middle, and
   two things specific to Spack's CI taken out: the padding in install paths
   and the instructions for reproducing a build. Without that mark (the job died
   before its script, or the log hit GitLab's size limit) it is the end of
   the log. Until GitLab has archived a log, which happens some time after
   the job, it ignores the range and sends the whole log. A log longer than
   64 KB is then not read but asked for again later: after 10 minutes, then
   at doubling intervals for most of a day.
5. **Render.** Pages of the affected pull request are regenerated and written
   as `page.html` and `page.txt`, each with a `.gz` twin that nginx serves
   through `gzip_static`. Files are replaced atomically and only when their
   content changed.

State is the last 7 days of pipelines in memory, with a snapshot file so that a
restart continues where it stopped. Only failed jobs are stored. Logs are not,
except for the excerpts, which are files on the site (about 1.5 KB compressed
per failed job) and are deleted with their pipeline.

Pull request branches are shown the way GitHub writes them, `owner:branch`, so
people can search a page for their name. The mirrored branch name does not
contain the owner, so it is looked up on GitHub: 100 pull requests per request
on a fresh start, single lookups afterwards, every answer kept. This fits
GitHub's unauthenticated limit of 60 requests an hour.

**Webhooks** are optional. With `WEBHOOK_SECRET` set, the daemon listens on
`127.0.0.1:8787` for GitLab "Pipeline events" and "Job events", which makes
updates immediate. Polling stays on, so a missed event only costs time.

## What it costs

Measured on a virtual machine with 1 CPU and 512 MB of memory, mirroring
`spack/spack-packages` (about 300 pipelines, 5,000 child pipelines and 800
failed jobs per week):

- **Server.** The daemon uses about 16 MB of memory and 0.2% of the CPU. The
  generated site is 13 MB. nginx served a pull request page 113,000 times per
  second in a same-host benchmark.
- **GitLab.** Requests go over one connection, one at a time. With 18 pipelines
  and 48 child pipelines running, the daemon made 72 requests in five minutes,
  about one every four seconds: two list requests per poll, one count query per
  running pipeline every 5 minutes, and a few requests for each pipeline that
  changed, and one for the log of each job that failed. Asking for the
  running jobs as well made the count query slower, about 1.7 instead of 1.2
  seconds, with an answer of up to 16 KB. A fresh start costs
  roughly 1,300 requests spread over ten minutes, followed by the logs of the
  week's failed jobs at one every two seconds.
  `REFRESH_SECS` and `POLL_SECS` set the pace; webhooks make most of the
  polling unnecessary.

## Build

```sh
cargo test
cargo build --release
```

`./build-linux.sh` cross-compiles a static x86_64 Linux binary to
`target/x86_64-unknown-linux-musl/release/gitlab-status`. It needs
`rustup target add x86_64-unknown-linux-musl` and `zig`, which serves as the C
cross compiler for the TLS library.

## Deploy

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin gitlab-status
sudo install -m 755 gitlab-status /usr/local/bin/
sudo install -m 644 deploy/gitlab-status.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now gitlab-status

sudo install -m 644 deploy/nginx-snippet.conf /etc/nginx/snippets/gitlab-status.conf
sudo install -m 644 deploy/nginx.conf /etc/nginx/sites-available/gitlab-status
sudo ln -s ../sites-available/gitlab-status /etc/nginx/sites-enabled/
sudo nginx -t && sudo systemctl reload nginx
```

The unit runs the daemon as its own user with a 64 MB memory cap. systemd
creates `/var/lib/gitlab-status` for it: `www/` is the site, `state.json` the
snapshot.

`deploy/nginx.conf` is the site: set its `server_name` and add TLS, for example
with `certbot --nginx`. It includes `deploy/nginx-snippet.conf`, which holds the
routing rules and can be replaced on updates without touching the site file.
The snippet has the repository path `spack/spack-packages` written out; change
it there for another project.

The first start loads the details of a week of pipelines, which takes about ten
minutes. Pages are usable meanwhile, newest pull requests first.

## Configuration

Environment variables, for example in `/etc/gitlab-status.env`, which the unit
reads.

| Variable | Default | |
| --- | --- | --- |
| `OUT_DIR` | `./www` | directory the site is written to |
| `STATE_FILE` | unset | snapshot to resume from after a restart |
| `GITLAB_URL` | `https://gitlab.spack.io` | GitLab instance |
| `GITLAB_PROJECT` | `spack/spack-packages` | project path on GitLab |
| `GITLAB_TOKEN` | unset | API token; not needed for public projects |
| `GITHUB_REPO` | `spack/spack-packages` | GitHub repository the pull requests come from |
| `GITHUB_TOKEN` | unset | raises GitHub's rate limit for the `owner:branch` lookups |
| `RETENTION_DAYS` | 7 | how far back pipelines are kept |
| `POLL_SECS` | 20 | interval between polls for changed pipelines |
| `REFRESH_SECS` | 300 | how often running pipelines are looked at again |
| `REQUEST_GAP_MS` | 100 | minimum pause between two GitLab requests |
| `EXCERPT_BYTES` | 4096 | how much of the end of a failed job's log to keep and show; 0 for none |
| `WEBHOOK_SECRET` | unset | enables the webhook receiver; the secret token configured in GitLab |
| `WEBHOOK_LISTEN` | `127.0.0.1:8787` | address of the webhook receiver |

To use webhooks, set `WEBHOOK_SECRET`, uncomment the `location = /hook` block
in the nginx snippet, and add a webhook to the GitLab project with the URL
`https://<your host>/hook`, the same secret token, and the triggers "Pipeline
events" and "Job events".

## Assumptions

The pull request features rely on how Spack's CI is set up:

- A mirror pushes each GitHub pull request to GitLab as a branch named
  `pr<number>_<branch>`, containing GitHub's test merge commit
  (`Merge <head> into <base>`). That is how pipelines are matched to pull
  requests and to the commits people see on GitHub.
- A pipeline starts one child pipeline per stack through trigger jobs named
  `<stack>-build`.

Other branches get a page under `/<owner>/<repo>/tree/<branch>`.

Log excerpts are read from the address behind GitLab's "raw log" button, which
needs no token when the project's job logs are public. For a private project
there are no excerpts.

## License

MIT, see [LICENSE](LICENSE).
