# gitlab-status

Fast, static status pages for a GitLab project's CI pipelines.

With parent/child pipelines, finding out which jobs failed on a PR requires
opening the parent pipeline on GitLab and then clicking through each child
pipeline individually. `gitlab-status` mirrors the past week of pipelines into
small, pre-rendered pages instead: one page per pull request, listing failed
jobs from all child pipelines together with links to their logs.

It is a single daemon that polls GitLab and writes static files for nginx to
serve. It was written for [Spack](https://github.com/spack/spack-packages),
whose pull requests are mirrored from GitHub to GitLab for CI, and the defaults
point there.

## Pages

URLs match GitHub's layout, so replacing `github.com` in a pull request URL with
this site's hostname takes you directly to its CI status.

| URL | Description |
| --- | --- |
| `/` | Latest pipeline for every branch (running, finished in the last 24 hours, older), with job counts and failures, the longest-running jobs of all running pipelines, and the jobs waiting for a runner grouped by runner tags |
| `/<owner>/<repo>/pull/<number>` (also `…/files`, `…/checks`) | Latest pipeline for a pull request: failed jobs, active jobs while running, and earlier pipelines |
| `/<owner>/<repo>/commit/<sha>`, `/<owner>/<repo>/pull/<number>/commits/<sha>` | Pipeline status for a specific commit (either the PR head or the CI merge commit) |
| `/<owner>/<repo>/tree/<branch>` | Pipeline status for a non-PR branch |
| `/<owner>/<repo>/job/<id>` (also `….txt`) | Excerpt from the end of a failed job's log (plain text only) |
| `/waiting` | The jobs waiting for a runner, grouped by runner tags, each with its pull request, stack, pipeline, and wait time |
| `/floor` | The running pipelines as the floor of a warehouse in 3D, to walk around in (HTML only, needs WebGL 2) |
| `/floor.json` | The data of that page: the running, waiting, and failed jobs of every running pipeline, the runner tags they need, and how the pipelines that ended in the last 15 minutes did |
| `/sync.txt` | Single-line sync timestamp and remaining backlog |
| `/status.json` | Sync status, queue length, and request/error counters |
| `/llms.txt` | Site summary for LLM agents |

Every page is generated in both HTML (for browsers) and plain text (for `curl`,
scripts, and agents). The plain-text version is much smaller (a PR page that is
37 KB of HTML is under 1 KB of text). nginx chooses the format from the `Accept`
header (HTML if it includes `text/html`, plain text otherwise). Appending `.txt`
or `.html` to a URL forces that format.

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
  e4s: 26041377 llvm@21.1.0 /x4vmrnu E4S, 44m 10s (usually 1h 2m)
  hep: 26040512 root@6.36.04 /b2kq7ea HEP, 31m 2s (usually 38m 40s)
older pipelines:
  1960182 failed, 2026-11-30 22:50 UTC, 10 failed jobs
end of a job's log: /spack/spack-packages/job/<id>.txt
full log: https://gitlab.spack.io/spack/spack-packages/-/jobs/<id>/raw
```

If a failed job **also fails elsewhere** (in the latest pipeline of `develop` or
other pull requests), that is noted next to the job, which usually indicates an
existing failure unrelated to the PR. Because Spack job names include the spec
hash, this matches the exact same build. When a branch's newest pipeline is
still running, its most recent finished pipeline is included as well.

Running pipelines also show their **longest-running jobs** (builds like `llvm`
or `paraview` can take hours) and how many jobs are waiting for a runner, along
with the snapshot timestamp. A pipeline with jobs waiting but none running is
blocked on runners rather than on a slow build. Below the table of running
pipelines, the overview lists the ten longest-running jobs across all of them,
to show which builds hold runners the longest.

Next to each job's running time is how long it **usually takes**: the median of
up to nine earlier runs of the same package in the same stack, shown once at
least three runs are recorded. Runs are matched by package name only, so they
may be other versions or variants, which makes this a rough estimate. On the
HTML pages it is dimmed and in a column of its own, to keep history apart from
live times. A job is marked with `!` when it **runs unusually long**: more than
twice that median plus ten minutes. That is a hint that it may be stuck, not a
finding.

Below the longest-running jobs, the overview groups the **jobs waiting for a
runner** by runner tags, longest wait first. This tells a burst from a
shortage: many jobs waiting for a minute are a burst, a few waiting for an hour
point to a shortage of that kind of runner. The longest wait is not a queue
position, since GitLab does not assign jobs in arrival order. Jobs still
waiting also skew high, because jobs that got a runner quickly are already
running. So next to the longest wait, the table shows how long a job with those
tags **usually waits**: the median wait of running jobs that got a runner in
the last hour (a sample, as it leaves out jobs that have already finished).
The tags of a row link to `/waiting`, which lists each waiting job with its
pull request, stack, pipeline, and wait time.

The site uses plain HTML and CSS with automatic light/dark mode and a 60-second
meta refresh. The only JavaScript on these pages is a one-liner that fetches
`/sync.txt` into the footer so the last-synced time stays up to date without
rewriting every page on each poll. Without JavaScript, the footer links directly
to `/sync.txt`.

### The floor

`/floor` shows the same running pipelines as a warehouse floor in 3D, to see
where jobs pile up. It is one static page without dependencies that draws
`/floor.json` with WebGL 2 and reads it again every 30 seconds. Whoever opens
it is the supervisor of the floor: they stand between the staged jobs of two
pull requests and look east, the way the jobs go. Jobs move away from there
through four areas, and a box is a job:

| On the floor | Meaning |
| --- | --- |
| Small grey cubes at the west end, a row per pipeline | Staged jobs: created, but waiting for jobs they depend on. Only their number is known |
| Blue boxes in a lane per set of runner tags | Jobs waiting for a runner with those tags. Each stands on a post that is 1 m high for every 10 minutes it has waited |
| Painted bays to the east of each lane | The most jobs seen running at once with those tags in the past week |
| Green boxes in the bays | Running jobs. The frame is how long the job usually takes, the fill how long it has run |
| Orange box with a blinking beacon | A job that runs unusually long (the `!` of the other pages) |
| Dark cubes in frames at the east end | Finished jobs of a stack; the frame is all of its jobs |
| Red boxes in a red frame | Failed jobs of a pipeline; pale ones are allowed to fail |
| A burst red box, a whole one, one with an hourglass | A job that failed in its script, through its runner or GitLab, or by running out of time |
| A grey strap around a red box | The job also fails in another branch or pull request, so it was probably not broken here |
| Smoke over a bay | The job that ran there failed through its runner since the last reading |
| A blue frame over a lane | The usual wait for those runners; a box above it has waited longer than usual |
| A lorry or a train under the finished jobs | The pipeline of a pull request or of a branch. It backs in when the pipeline is new and drives off when it has ended: with white lamps if it passed, with blinking red ones if it failed |
| A figure on a large crate | What is in it: a dragon for `llvm`, a snake for a Python package, and a bar code made from the name for most others |
| A crane over a lane | It carries the jobs that got a runner since the last reading into their bays |
| Belts from the bays to the docks | They carry the jobs that finished since the last reading, as parcels, to the lorry or train of their pipeline, and those that failed to the cage |
| A robot at a bay | The runner. An outline is a bay that is not in use; one that scratches its head has a job that runs unusually long; one hanging its head had a runner failure |
| Arcs over a selected pipeline | Its jobs across the four areas: staged to waiting, waiting to running, running to finished or failed |
| The board over the end of the bays | The jobs that have run the longest. It hangs from the roof and faces the supervisor. Clicking a line goes to the job |
| The cat | It sits on the job that has run the longest. It is not a job |
| Anything yellow | Not a job either: the vehicles, their bays and the painted walkway, the X closing the pad, the rails of the lookout, and the vest of the supervisor |
| A helicopter in a red ring with a bar through it, on a post at the pad | Flying in a warehouse does not meet the safety standards. It is the one red thing on the floor that is not a failed job |
| The deck on legs next to the forklift | The lookout. Its stairs lead 4 m up, from where one sees over the crates to the lanes and the bays |
| The girders and lamps overhead | The hall. It and what hangs from it are only drawn for one who is under its roof, as they would hide the floor from above |

The volume of a box is the job's usual run time, so `llvm` is a crate and
`zlib` a parcel. This makes the common bottlenecks look different. A shortage of
runners is a lane with tall posts in front of full bays. A burst is a full lane
with low posts. Slow builds are a few large boxes holding the bays of one lane.
A pipeline that waits for its own dependencies has many staged cubes and
little in the lanes.

Colors show the state of a job, not its pipeline. Clicking a box, or a row in
the list of pipelines, selects a pipeline and dims all others. Hovering over a
box shows the job, and clicking it adds links to the job on GitLab and to the
pipeline's page.

There are six ways to get around, and one to look from elsewhere. Five of
them meet the safety standards of a warehouse:

| | How | Keys |
| --- | --- | --- |
| On foot | The page opens this way, 1.7 m above the floor. Crates, racks and lorries are in the way, as they would be | `W` `A` `S` `D` to walk, `Shift` to run, drag to look, scroll for a closer look |
| The tricycle | The way across the hall in a hurry. It is parked to the left of where the aisle of the supervisor opens. `Enter` next to it gets on, and `Enter` again gets off where it then stands. It rolls on when it is not pedalled, and turns as far as it goes, so not where it stands | `W` to pedal, `S` to brake, `A` `D` to steer, `H` for the bell, `Shift` for speed, `V` for the view from the saddle |
| The scissor lift | The way to see the floor from above. It is parked behind the lookout. Its platform goes up to 9 m; while it is up the lift only creeps, and one who gets off is let down first | `E` `Q` to raise and lower the platform, `W` `S` to drive, `A` `D` to steer, `V` for the view from behind |
| The overhead gantry | Across the hall from above, on rails under the roof. Its lift stands next to the scissor lift; `Enter` there gets on, and `Enter` again returns to the floor. Its cab stays clear of the cranes and below the lamps | `W` `A` `S` `D` to glide on the rails, `E` `Q` for height, `Shift` for speed, `H` to chime, `V` for the view from behind |
| The forklift | It is parked to the right of where the aisle opens, and is entered and left the same way | `W` `S` to drive, `A` `D` to steer, `Q` `E` for the forks, `H` to honk, `V` for the view from behind |
| The helicopter | Flying in a warehouse does not meet the safety standards, as the sign at its pad shows. The helicopter is there all the same, and is entered and left like the others. Flown slowly it can be set down on anything, and one who gets out in the air is landed first. Flown into something it crashes | `W` `S` to fly on or back, `A` `D` to turn, `E` `Q` to go up and down, `Shift` for speed, `V` for the view from the seat |
| A viewpoint | `Overview` and the other viewpoints, the tour, the search and a click on the board move a camera and leave the supervisor where they stand. `Enter` goes back to them | `W` `A` `S` `D` `Q` `E` move the camera, scroll zooms |

The page keeps the helicopter and says only once that it should not be
flown: with a sign at its pad, and a yellow X painted over the H for those
looking from above. The rest it shows. While the rotor turns, the lamps at
the corners of the pad blink red, and under a helicopter that flies low the
crates on the floor sway and the cat jumps. And it crashes as one would in a
hall: into the girders, lamps and columns, into the board and whatever else
hangs from the roof, into the runways of the cranes and the gantry, into
what stands higher than it flies, and into the floor when it comes down too
fast. It then falls, the supervisor climbs out, and after a while another
helicopter stands on the pad. Between the girders the roof is open, and over
it nothing is in the way. The helicopter has no key of its own, unlike the
others.

`B` gets on the tricycle from anywhere, `L` on the scissor lift, `G` on the
overhead gantry and `F` into the forklift, and a double click on the floor, or a click on the plan in the
corner, puts the supervisor there. The plan shows every job as a dot of its
color with east at the top, so that a queue shows to somebody who stands
behind a crate. While one walks, rides, drives or flies the panels are
reduced to a title and the numbers; `I` or the button with three lines shows
them in full. When the mouse is left alone, a dot marks the
middle of the view, and what is under it and within 30 m is described as if
the mouse were over it.

Everything is seen looking east, the overview from above too, so that the
runners are side by side across the screen and a sign needs one face to be
read. Names are part of the hall and not text over it. A pull request has its
number and branch on a board at the head of its staged jobs, and the bar under
that board is its jobs by state, in the order of the floor. The runners are
grouped by the architecture in their tags, with one large board for a group
that hangs from the roof, and the sign of a lane only says what differs within
it, such as `LARGE PUB`. The names of the groups and of the four areas are
also painted on the floor. That is for one who flies or looks from above, who
does not see what hangs from the roof: a name is read from a board or from
the floor, never from both. The post under a waiting job changes tone every
metre, which is every 10 minutes. Hovering gives the full tags and the numbers.
`/floor#waiting` and the other viewpoints can be linked to.

`T` starts a tour, in which the camera visits what matters most: the longest
wait, the job furthest over its usual time, the pipeline with the most
failures. `/floor#tv` is the tour without the panels, for a screen on a wall.
`R` rides the selected job, `/` finds jobs by name, stack or tags with spires
over the matches, `P` saves a timestamped PNG postcard of the view, `,` and `.` step
through the last 40 readings the page has seen, `N` cycles day, night and night
by the clock, and `M` turns sound on. `?` lists the keys.

`/floor?perf` shows in a corner what a frame costs on the machine at hand:
the time from frame to frame, the part of it that is JavaScript, and how many
boxes were built for it. The boxes of the jobs are kept from one frame to the
next while nothing about a job changed; `/floor?check` builds them again every
frame all the same and counts the frames in which they differ, which should be
none.

A job only moves when a reading showed that it did. What else moves, such as a
robot at work or the cat's tail, says nothing, and stops a minute after the
last input. Nothing moves for someone who asked their system for reduced
motion.

Some of this is an approximation:

- GitLab does not say how many runners there are, so the bays are the most
  jobs that were seen running at once. With autoscaling runners that is not a
  limit, and after a restart without a snapshot it starts from zero.
- GitLab lists at most 100 running and 100 waiting jobs per stack. The rest
  are drawn as plain boxes in a lane of their own ("tags not listed").
- Each pipeline is read every five minutes, at its own time. Boxes only move
  when a new reading differs from the last one; nothing in between is shown.
- A job that was not seen before has no usual run time. While running, its
  volume is the time it has run so far, and it has no frame.

## How it works

There is no database and, by default, no listening socket. The daemon only makes
outbound HTTPS requests and writes static files to disk.

1. **Poll** (every 20 s): Two list requests query GitLab for parent and child
   pipelines updated since the last poll.
2. **Detail:** For each updated pipeline, the daemon fetches its trigger jobs
   (mapping stacks to child pipelines) and the failed jobs of any failing
   pipelines.
3. **Progress:** Every 5 minutes for each running pipeline, a single GraphQL
   query fetches job counts (total, finished, failed) across all child
   pipelines. This drives the progress display and detects new failures so
   failed jobs are only re-fetched when the failure count changes. While some
   stacks still have their jobs generated, the count is of the jobs so far and
   is shown as preliminary; the stacks to come are shown with what their
   generate job in the parent pipeline does (running or waiting for a runner,
   and for how long), as the jobs of the parent below tell. The same
   query returns currently running jobs (with start times) and pending jobs
   (with their names), both with the tags they need a runner to have and when
   they were ready to run.
   GitLab returns at most 100 of each per child pipeline, so if more than 100
   jobs are running in a single stack, the longest-running one may not appear,
   and of more than 100 waiting jobs the tags of the others are not known.
   A job that was running at one check and is absent at the next has ended in
   between, which gives its run time to within the refresh interval without any
   further request. These run times say how long a job usually takes, which
   is also what a job that runs unusually long is compared with; failed and
   canceled jobs are not counted.
4. **Log excerpts:** When no higher-priority detail requests are pending, the
   daemon fetches the last 64 KB of each failed job's log using an HTTP Range
   request, at most once every 2 seconds. Because the tail of a GitLab log is
   usually `after_script` and artifact upload output rather than the failure
   itself, the extractor uses GitLab Runner's section markers to take the last
   4 KB of `step_script`. It strips timestamps and ANSI color codes, truncates
   long lines in the middle, and removes Spack-specific noise (install-path
   padding and local reproduction instructions). If no `step_script` marker is
   present (e.g. if the job failed before its script ran or hit GitLab's log
   size limit), it falls back to the end of the log. Until GitLab archives a
   job's log, it ignores the `Range` header and returns the full log; if that
   log is larger than 64 KB, the daemon skips reading the body and retries with
   exponential backoff starting at 10 minutes (up to ~21 hours).
5. **Render:** Affected PR, branch, and commit pages are regenerated as `.html`
   and `.txt` files along with pre-compressed `.gz` copies for nginx's
   `gzip_static`. Files are written atomically and only when their content
   changes.

The daemon keeps the last 7 days of pipelines in memory and periodically writes
a JSON snapshot so restarts resume without a full backfill. Only failed jobs are
stored, the jobs that are running or waiting for a runner at the moment, the run times of the last
nine finished jobs per package and stack, and the most jobs seen running at once per set of runner tags and day. Full logs are never stored; only the excerpts are saved on disk (about
1.5 KB compressed per failed job) and cleaned up once their pipeline expires.

Pull request branches are displayed in GitHub's `owner:branch` format so users
can search for their username. Because mirrored branch names omit the owner, the
daemon fetches labels from the GitHub API (100 PRs per page on initial backfill,
individual lookups afterward) and caches all results, including missing PRs.
This stays within GitHub's unauthenticated limit of 60 requests per hour.

**Webhooks** are optional. Setting `WEBHOOK_SECRET` starts a listener on
`127.0.0.1:8787` for GitLab "Pipeline events" and "Job events" so updates appear
immediately. Polling remains active as a fallback in case an event is missed.

## Resource usage

Measured on a 1 vCPU / 512 MB RAM VM mirroring `spack/spack-packages` (~300
pipelines, ~5,000 child pipelines, and ~800 failed jobs per week):

- **Server:** ~16 MB RAM, ~0.2% CPU, 13 MB on disk. In a localhost benchmark,
  nginx served a PR page at 113,000 requests/second.
- **GitLab API:** All requests use a single persistent connection, one at a
  time. With 18 parent pipelines and 48 child pipelines running, the daemon made
  72 requests in 5 minutes (~1 request every 4 seconds): two list requests per
  poll, one GraphQL query per running pipeline every 5 minutes, detail requests
  for updated pipelines, and one log request per failed job. Including running
  and pending jobs in the GraphQL query increased its latency from ~1.2 s to
  ~1.7 s (responses up to 16 KB). A cold start takes roughly 1,300 requests over
  ~10 minutes, followed by log excerpts for the week's failed jobs at one every
  2 seconds. Adjust `REFRESH_SECS` and `POLL_SECS` to tune request volume;
  enabling webhooks reduces the need for frequent polling.

## Build

```sh
cargo test
cargo build --release
```

The floor is a page of its own and has its own checks, which take half a
minute and need Node 22 or later and a Chromium (`$CHROMIUM`, or `chromium` on
the path):

```sh
node tests/floor/suite.js
```

They open `src/floor.html` in one headless browser with the readings in
`tests/floor/data`: that it loads, that walking, the vehicles, the lookout
and the viewpoints do what they should, that the kept boxes of the jobs are
never stale, that the page stops drawing when it is left alone, and that 23
fixed views are drawn as before, byte for byte. Those pictures depend on the
renderer of the machine, so they are kept in `target/floor-golden` and not in
the repository; the first run takes them. To see that a change leaves the
picture alone, run the checks before the change and again after it, and after
a change that is meant to alter the picture take new ones with
`UPDATE=1 node tests/floor/suite.js golden`.

`./build-linux.sh` builds a static `x86_64` Linux binary to
`target/x86_64-unknown-linux-musl/release/gitlab-status`, on Linux as well as
on macOS. rustup installs the Rust target by itself (`rust-toolchain.toml`).
The TLS library also needs a C compiler for that target: `musl-gcc` on
`x86_64` Linux (`apt install musl-tools`), or `zig` on any host.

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

The systemd unit runs the daemon as a dedicated user with a 64 MB memory limit
and creates `/var/lib/gitlab-status` (`www/` for the static site, `state.json`
for the snapshot).

`deploy/nginx.conf` defines the server block: set `server_name` and configure
TLS (e.g., with `certbot --nginx`). It includes `deploy/nginx-snippet.conf` for
the routing rules, so the snippet can be updated without modifying the site
config. The snippet hardcodes `spack/spack-packages`; update it if you are
mirroring a different repository.

Initial startup backfills a week of pipeline details in about 10 minutes. Pages
are served as they are generated, starting with the newest pull requests.

## Configuration

Settings are configured via environment variables (for example, in
`/etc/gitlab-status.env`, which the systemd unit loads).

| Variable | Default | Description |
| --- | --- | --- |
| `OUT_DIR` | `./www` | Output directory for the generated site |
| `STATE_FILE` | unset | Path to the JSON state snapshot for resuming across restarts |
| `GITLAB_URL` | `https://gitlab.spack.io` | GitLab instance URL |
| `GITLAB_PROJECT` | `spack/spack-packages` | GitLab project path |
| `GITLAB_TOKEN` | unset | GitLab API token (optional for public projects) |
| `GITHUB_REPO` | `spack/spack-packages` | GitHub repository that pull requests are mirrored from |
| `GITHUB_TOKEN` | unset | GitHub API token to raise rate limits for `owner:branch` lookups |
| `RETENTION_DAYS` | `7` | Number of days of pipelines to keep |
| `POLL_SECS` | `20` | Interval between GitLab pipeline list polls |
| `REFRESH_SECS` | `300` | Interval for re-checking running pipelines |
| `REQUEST_GAP_MS` | `100` | Minimum delay between GitLab requests |
| `EXCERPT_BYTES` | `4096` | Maximum bytes to keep from a failed job's log (`0` disables excerpts) |
| `WEBHOOK_SECRET` | unset | Enables the webhook receiver; must match GitLab's secret token |
| `WEBHOOK_LISTEN` | `127.0.0.1:8787` | Listen address for the webhook receiver |

To enable webhooks, set `WEBHOOK_SECRET`, uncomment the `location = /hook` block
in `deploy/nginx-snippet.conf`, and add a GitLab project webhook pointing to
`https://<your-host>/hook` with the same secret token and "Pipeline events" and
"Job events" enabled.

## Assumptions

The pull request features rely on Spack's CI conventions:

- A mirror pushes each GitHub PR to GitLab as `pr<number>_<branch>` using
  GitHub's test merge commit (`Merge <head> into <base>`). This is how pipelines
  are associated with PR numbers and GitHub head commits.
- Parent pipelines launch one child pipeline per stack via trigger jobs named
  `<stack>-build`.

Other branches are served under `/<owner>/<repo>/tree/<branch>`.

Log excerpts are fetched from GitLab's raw job log URL, which does not require
authentication for projects with public job logs. Excerpts are not fetched for
private projects.

## License

MIT, see [LICENSE](LICENSE).
