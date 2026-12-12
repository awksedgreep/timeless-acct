# Changes

## Unreleased

### Added

- `feed`: what `watch` shows, as a line of JSON for each reading, for a
  program that draws it. What to look at is asked for on its standard
  input. See [docs/feed.md](docs/feed.md).

## 0.3.0

### Upgrading

- **The store is upgraded in place, one way.** The collector now uses
  timeless-libsql 0.15.0, and on its first start brings the store's
  tables over to it; compaction then writes chunks an older engine cannot
  read. A 0.2 binary cannot read the store afterwards, so copy it first
  if you may want to go back: stop the collector, then
  `sudo cp -a /var/lib/timeless-acct /var/lib/timeless-acct.0.2` (or
  your own `~/.local/share/timeless-acct`).
- **The unit moves** from `/etc/systemd/system` to
  `/usr/local/lib/systemd/system`, so that what you change goes in a
  drop-in (`sudo systemctl edit timeless-acct`) and an upgrade leaves it
  alone. An older install's unit in `/etc` hides the new one;
  `dist/install.sh` says so and what to do. `--uninstall` now also
  removes `/etc/sysusers.d/timeless-acct.conf`.
- **Readers give up their capabilities.** A binary given file
  capabilities with `setcap` holds them for everyone who runs it; `top`,
  `exits`, `trees` and `watch` now drop them before they do anything.
  Better still, grant them only to a copy that only you can run:
  `timeless-acct check` says how.

### Changed

- A process's memory is what it holds, not the files it has mapped: a
  new series, `proc_private_bytes` (`RssAnon` + `RssShmem`), is the
  memory column, the sort, and a selected row's history, and a unit shows
  its anonymous memory rather than its group's file cache.
- Over its limit, the store keeps a day of samples while spans, rollups
  and records give way, and then gives up samples to an hour at most; it
  never prunes samples the coarsest rollup is not yet made from. A
  filesystem with less than 128 MiB free counts as over the limit. Before,
  samples went first, down to their last hour.
- `watch` can be rewound as far back as exits and jobs are kept (thirty
  days), not only samples (seven); before the samples, it says that none
  are kept from then.
- `watch` costs a third less when idle: the live view reads only what
  the screen shows, and the store is read again only when it has moved.
- `m` in `watch` goes to the sample after a row and selects the row
  there.
- Readers say which store they read when there is more than one they
  could have, and an empty answer names the store it came from.
- Times: a time of day alone is the last one there was (`23:00` just
  after midnight is yesterday's); `Z` and `+02:00` offsets are taken; an
  all-digit time before 2001 is refused rather than read as 1970; a
  refusal names its flag and says what would do.
- `exits` and `trees`: a process killed by SIGPIPE (`yes | head`) is not
  a failure; `--comm` matches a name longer than the 15 characters the
  kernel keeps; `--status` takes `segv`, `sigsegv` and `SIG11`.
- `trees --unit` is on whichever host the store holds, `--host` is a
  filter of its own, and jobs are listed in the order their headers say.
  `exits` has `--width`, and `--summary` takes half the time.
- The unit's sandbox: `systemd-analyze security` scores it 2.3 (OK),
  from 5.8; it starts after `time-sync.target`, and has 90 seconds to
  stop.
- The http sink trusts the host's certificate store.
- The engine is pinned to a commit, not its main branch; the crate needs
  Rust 1.88; CI checks every push.
- Release binaries for x86_64 and aarch64 Linux, each with its manual,
  completions, unit and installer, and the licenses of what it is built
  from (`THIRD-PARTY-LICENSES`, also in the image).
- A manual (`man timeless-acct-exits`), and completions for bash, zsh
  and fish, which `install.sh` puts in place;
  `timeless-acct completions <shell>` prints them.
- The I/O totals by command and by user count the processes that began
  or ended in the interval, as the CPU totals did.
- A container or machine running a systemd of its own has its units
  named within it (`machine-web.scope/sshd.service`), not added into
  the host's of the same name.
- Widths are counted in terminal columns: a command line with CJK or
  emoji is cut where the column ends.

### Fixed

- A process's text (command line, name, the units it made) is shown with
  what a terminal would act on written out, `\x1b` for an escape: a
  process could otherwise move the cursor, retitle the terminal, or
  write to the clipboard of whoever read the store.
- An exit is matched to the process seen alive after a suspend or a
  wall-clock step: it kept its command line and unit, and was not
  written twice with its whole CPU in one interval.
- A unit that sits empty keeps its account: when something ran in it
  again, all it had ever used went into one interval (3,150% CPU).
- Processes ended but not yet reaped are not tracked again after their
  exit was accounted.
- taskstats version 15, whose fields the kernel rearranged, is refused
  with a warning, rather than read wrong.
- `trees` finds the larger jobs among many small ones, and a closed pipe
  (`| head`) ends it quietly.
- Lineage: a process that leaves its group, as a daemon does with
  `setsid()`, roots the job it starts, whether or not a sweep saw it
  first.
- The HTTP sink sends to each plane on its own: one that is down keeps
  none of the others waiting, it is asked again after a wait that doubles
  to five minutes, and a body a plane refuses (a 4xx) is dropped rather
  than sent again forever. What waits is bounded at 64 MiB a plane. A
  token sent over plain HTTP to another host is warned of.
- A network filesystem that does not answer no longer stops collection:
  its fill level is asked for on a thread of its own, with half a second
  to answer.
- Maintenance and flushing go on past a step that fails, and say each;
  what is held is flushed before each maintenance pass.
- `watch`: SIGTERM and SIGHUP give the terminal back, Ctrl-Z suspends
  it, and the keys fit 24 rows. Back to live shows now, with rates over
  the last few seconds rather than the time away. A store that could not
  be read says so, rather than that the collector was not running. A
  store read while stopped is read again once a collector starts. Ended
  jobs stay while a filter is typed, and a running job is what the
  collector's `--trace-max-age` says it is.
- A wall clock stepped back no longer stops collection for the length of
  the step.
- Without `/sys`, exits are heard from every CPU, not CPU 0 alone.
- A command line is read as far as it is kept, not to its megabytes, on
  the thread exec events wait on.
- A user's name is asked again: a `DynamicUser=` uid kept the name of
  the first service lent it.
- The threads of a process whose last record was lost are not added into
  the next process given its pid.
- A new process's first seconds of CPU are in the totals.
- A store over its limit is not pruned for a log a reader holds open.
- A carriage return in a label is stored as one, as in the record.


## 0.2.5

- A connection to a socket with `Accept=yes` is named for the socket's
  service, `galera-clustercheck@.service`, where it was a unit of its own
  named for the connection (#26). A health check made through such a
  socket every second was a new unit every second: on two production pods,
  11% of the series, and a span index of 100 bytes a span, twice the spans.

## 0.2.4

- A store in a standard place, so starting, watching, and stopping need
  nothing said about where (#25). `run` records into the user's own
  store, `~/.local/share/timeless-acct`, or as root into the host's,
  `/var/lib/timeless-acct`; `watch`, `top`, `exits`, and `trees` read the
  user's own if there is one and the host's otherwise. `--data-dir` and
  `TIMELESS_ACCT_DATA` still name another. The old default was
  `timeless-acct-data`, relative to wherever the command was run.

- The service keeps a local store in `/var/lib/timeless-acct`, where it
  had sent to the planes; it runs as a `timeless-acct` user of its own
  (`dist/timeless-acct.sysusers`) instead of `DynamicUser=`, and the
  members of the `timeless-acct` group may watch it. `dist/install.sh`
  installs, upgrades, and uninstalls it.

- A store's files are as private as its directory: `0600`, or `0640`
  where the directory lets its group in. A reader refused a store says so,
  and how to be let in, where it said the store did not exist.

- A stopped store can be read by someone who may not write beside it, a
  member of its group or a read-only mount: with no collector holding it,
  it is opened as immutable. Before, the reader was told it could not
  write a read-only database.

- A container image, `ghcr.io/awksedgreep/timeless-acct`, built from each
  version tag. It is a host agent in an image: rootful, with the host's
  PID, network, and cgroup namespaces and three capabilities. In a
  rootless container the kernel refuses exit accounting.

- The viewer's header has the version beside the name.

- The warning when the kernel refuses exit accounting is one sentence
  again, without a run of spaces in the middle.

- The README is a quick start; what was in it is in `docs/`: running,
  watching, reading, what is recorded, and what it costs.

## 0.2.3

- The store engine is timeless-libsql 0.8.9 (from 0.8.6). Compaction
  sweeps end, are planned once, and merge small chunks: on the live
  workstation store raw samples went from 399 to 1,527 points a chunk and
  from 0.38 to 0.18 bytes a sample, and the collector's memory from about
  325 to 215 MiB. Reads of a few series among many seek past the rest of
  the chunk index.

- The store-limit test follows the merged chunks: the eight hours of
  samples that can go are now under a twentieth of its store.

- `cargo fmt` and `cargo clippy` are clean again.

## 0.2.2

- What each tick costs on the wire is counted, so a store can show wire
  against stored: `acct_written_bytes_total{plane="metrics"|"logs"|"traces"}`,
  cumulative from the bodies the encoders render. `rate(acct_written_bytes_total[1h])`
  against `rate(acct_store_bytes[1h])` is the compression over any window. (#13)

- The Jobs view no longer reads two hundred trees to show one. Figures
  come from one scan of the reach; the selected row's tree is read for it
  alone. (#8)

- Correctness fixes: the queue counter increments before the send so a
  concurrent drain cannot leak capacity (#14); a failed `/proc` read keeps
  what tracking knew instead of attributing uid-0 defaults (#15); a
  delayed exit for an old pid incarnation no longer drops the live one's
  exec record, and exits sharing a pid in one batch no longer collapse
  (#16); `watch` and the store respect `--host` in history, timeline,
  incidents, exits, records, and jobs (#17); `exits` bounds the store's
  work with `LIMIT` and `trees` orders and limits in SQL (#18).

- Hardening: the bearer token is redacted from `Debug`, db and lease files
  are `0600`, error bodies are capped (#19); exec descriptions re-read
  `stat` to drop pid-reuse mismatches (#20); netlink checks short sends,
  reports truncation as overrun, widens the ACK window, validates the CPU
  list, and backs off error spam (#21).

- Performance: the exit wait is indexed by pid, OTLP grouping is
  single-pass, fd walks are gated on reportable processes, label caches
  are pruned (#22).

- The viewer: `check` shares one HTTP agent, hunt dedup is bounded, `go`
  clamps stale selections, shifting from live lands on the last stored
  moment, and time fields no longer byte-slice the clock (#23, #24).

## 0.2.4

- The viewer keeps the pace of the store. It took samples to be ten
  seconds apart: a store sampled less often than every thirty seconds
  had an empty screen at most moments in the past, and one sampled every
  second was stepped through ten samples at a time.

- Looking for something in the viewer no longer stops the screen or
  takes gigabytes. Over an hour in which a quarter of a million processes
  ended, `/rustc` took 4 seconds among the exits and 25 among the jobs,
  and left the viewer at 2.85 GB; it takes half a second and under two,
  and the viewer is at 160 MB after. (#4, #5)
- A job is found by anything that ran in it, and not only by what it was
  started with. (#7)
- `esc` goes back from what is looked for before it leaves the viewer.
  (#6)

- The local store keeps less, and the same as a node: samples for 7 days
  (was 30), rolled up to five minutes for 30 days and to an hour for 180
  (was 180 days and forever), records for 30 days (was 90), spans for 30.
  A week of samples is enough to fight a fire with, six months has its
  value at the hour, and nothing is kept forever, because a forever tier
  holds every process that ever lived. They apply to a store when it is
  created; an existing store keeps what it was made with. (#10)

- A limit on what the local store may hold: `--store-limit`, 2 GiB
  unless told otherwise. Over it, the collector prunes the oldest of the
  least valuable kind at each maintenance pass, samples first and records
  last, never into the last hour. The store's size and limit are
  `acct_store_bytes` and `acct_store_limit_bytes`. (#11)
- `acct_interval_seconds` and `acct_process_interval_seconds` say how
  often the collector was told to look, so a reader can choose its
  lookback from the store. (#9)
- The engine is the one with series removed by retention, rollup chunks
  merged, and a changed window applied at the next pass
  (timeless-libsql `5bca399`). With the defaults, a series now goes with
  its hourly rollup after 180 days instead of staying forever.

- The viewer's day-long timeline tells both ends with their day. It
  read `21:12` at both, since the day was added only past a day. (#12)

## 0.2.1

- After a burst of processes the collector comes back to near the size
  it was. It had stayed at more than twice that: its maps and SQLite's
  page cache kept the room the burst had needed.

## 0.2.0

What is stored has changed shape in two places. A store written by 0.1.0
can be written to by 0.2.0, and keeps what it has the way it was written.

- **A span's service is `host/unit`**, where it was the unit. Two hosts
  that push to one traces plane no longer share their services.
  `trees --unit` looks for `host/unit`, and takes `--host`; it does not
  find the spans 0.1.0 wrote.
- **Every `unit_*` series has a `kind`**: `service`, `scope`, `slice`, or
  `manager`. It is a new label, so a unit's series begin again. (#1)

And what is not a change of shape:

- The queues between the listeners and the collector take memory as they
  fill, and hold eight and sixteen times what they did. 0.1.0 lost 7,850 exit
  records in two minutes of a large build, and 103,794 of 120,000 in a
  test; 0.2.0 lost none of either.
- Memory and disk are given back. The write-ahead logs are truncated
  after maintenance and limited to 8 MB, and what the allocator holds
  free is returned after every flush. A store of 47 MB had 95 MB of logs
  beside it, and the collector stayed at the size of its largest moment.
- The README says what the collector's memory is made of, and that a
  PromQL reader should pass `lookback_delta`. (#2)
- DESIGN.md no longer says a canvas element has at most one label. (#3)

## 0.1.0

The first version: the collector, both sinks, the viewer, and `top`,
`exits`, and `trees`.
