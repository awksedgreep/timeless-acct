//! Watching a host in a terminal: now, and at any moment the store holds.
//!
//! This is what the canvas is for, in the place a collector already is.
//! Now is read from the kernel by the collectors themselves, so it is on
//! the screen as it happens. Every other moment is read from the store.

mod data;
mod feed;
mod running;
mod state;
mod store;
mod view;

use std::collections::HashSet;
use std::io::{self, IsTerminal};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::Terminal;

use crate::accounting::{human_bytes, human_duration};
use crate::cli::WatchArgs;
use crate::clock;
use crate::collect::process::{ProcessCollector, ProcessOptions, Units};
use crate::collect::system::{SystemCollector, SystemOptions};
use crate::collect::units::UnitCollector;
use crate::model::MetricBatch;
use crate::procfs::process::parse_pid_stat;
use crate::procfs::system::parse_stat;
use crate::procfs::ProcRoot;
use crate::sink::embedded::release_freed_memory;
use crate::taskstats::epoch_now;

use data::{Sampled, Snapshot, Source};
pub use feed::feed;
use state::{Changed, State, Tab};
use store::{Reach, Store, SPACING};
use view::{draw, history_of, Detail};

/// How far back a series' last sample may be for the series to be there,
/// in samples of the store: a process that has ended has none.
const WITHIN: f64 = 3.0;
/// How far back a row's history goes.
const HISTORY: f64 = 600.0;
/// How far back jobs and exits are looked for.
const RECENT: f64 = 900.0;
const ROWS: usize = 200;
/// How long a job may have been running and still be one: the store's
/// rule for what is one trace, unless its collector says another.
const JOB: f64 = 3600.0;
/// How often what filtered reads of jobs took is given back, at most.
const RELEASE_EVERY: Duration = Duration::from_secs(30);
/// How long the first of a reading of the records may take before the
/// screen is drawn with what it found.
const FIRST_READING: Duration = Duration::from_millis(150);

/// Now, read from the kernel.
struct Live {
    system: SystemCollector,
    processes: ProcessCollector,
    units: Option<UnitCollector>,
    /// When the containers there are were last looked for: a walk of
    /// every control group, and they come and go seldom.
    containers_at: Option<Instant>,
    /// When the last reading was: the next one's rates are over the time
    /// since.
    read_at: Option<Instant>,
}

/// A live reading older than this is no difference to take rates from: a
/// viewer back from the past reads twice, and shows the second.
const STALE: Duration = Duration::from_secs(15);

/// How often the containers there are are looked for again.
const CONTAINERS: Duration = Duration::from_secs(30);

impl Live {
    fn new() -> Result<Self> {
        let root = ProcRoot::default();
        let stat = root.read("stat").context("read /proc/stat")?;
        let boot = parse_stat(&stat).boot_time as f64;
        let options = ProcessOptions {
            // Everything is on the screen that is there to be seen; what is
            // worth a series of its own is the store's concern.
            min_age: 0.0,
            // Open files and time waiting for a CPU are not on the screen,
            // and are most of what a sweep costs.
            full: false,
            ..ProcessOptions::default()
        };
        Ok(Self {
            system: SystemCollector::new(root.clone(), SystemOptions::default()),
            processes: ProcessCollector::new(root.clone(), options, Units::from_system(), boot),
            units: UnitCollector::new(root),
            containers_at: None,
            read_at: None,
        })
    }

    /// The jobs that are running, as of the last reading: of processes
    /// that began within `max_age` of their group.
    fn jobs(&self, max_age: f64, width: usize) -> Vec<store::Job> {
        running::running(self.processes.all(), epoch_now(), max_age, width)
    }

    /// A reading. The first has nothing to take a difference against, and
    /// has levels and no rates.
    fn read(&mut self) -> Snapshot {
        let now = Instant::now();
        self.read_at = Some(now);
        let wall = epoch_now();
        let mut batch = MetricBatch::new(wall as i64);
        self.system.collect(now, &mut batch);
        let sweep = self.processes.sweep(now, wall, &[], &mut batch);
        if let Some(units) = &mut self.units {
            if self
                .containers_at
                .is_none_or(|at| now.duration_since(at) >= CONTAINERS)
            {
                self.processes.set_containers(units.containers());
                self.containers_at = Some(now);
            }
            units.collect(now, &sweep.cgroups, &mut batch);
        }
        Snapshot::read(wall, &mut Sampled::new(&batch))
    }

    /// Now, for who looks every `refresh`. Back from the past, rates over
    /// the time away would be an average of it: it is read twice.
    fn now(&mut self, refresh: Duration) -> Snapshot {
        let stale = STALE.max(refresh * 2);
        if self.read_at.is_none_or(|at| at.elapsed() > stale) {
            self.read();
            std::thread::sleep(Duration::from_millis(500));
        }
        self.read()
    }
}

/// The store's pace around a moment: the smallest step in time, which is
/// from one of its samples to the next; and how far before the moment a
/// series may have its last sample and be there, which is the few samples
/// before it: of a store sampled every second as of one sampled every
/// minute.
fn pace(store: &Store, until: f64) -> (f64, f64) {
    let (finest, coarsest) = match store.spacing(until) {
        (Some(a), Some(b)) => (a.min(b), a.max(b)),
        (a, b) => {
            let only = a.or(b).unwrap_or(SPACING);
            (only, only)
        }
    };
    (finest.max(1.0), WITHIN * coarsest.max(1.0))
}

/// The stretch of `span` seconds a timeline shows: up to now, if the
/// moment looked at is within the stretch before now; and around the
/// moment, if it is further back than that. `last` is the last moment
/// stored.
fn stretch(at: Option<f64>, now: f64, last: f64, span: f64) -> (f64, f64) {
    let to = match at {
        Some(at) if at < last - span => (at + span / 2.0).min(last),
        Some(_) => last,
        None => now,
    };
    // It is drawn a column to so many seconds; a stretch that has moved by
    // less than a column is the same stretch.
    let column = span / 100.0;
    let to = (to / column).ceil() * column;
    (to - span, to)
}

/// How long a job may run, as the collector writing the store last said;
/// a store from before it said is the default's.
fn job_age(store: &Store, last: f64) -> Option<f64> {
    store
        .at(last, 3600.0)
        .series("acct_trace_max_age_seconds")
        .first()
        .map(|(_, age)| *age)
        .filter(|age| *age > 0.0)
}

/// Everything the screen shows, and where it is read from.
struct Watch {
    store: Store,
    live: Live,
    state: State,
    snapshot: Snapshot,
    detail: Detail,
    width: usize,
    /// How far back a series' last sample may be, at the moment looked at.
    within: f64,
    /// When the timeline was read, and of which stretch.
    timeline_read: Option<(Instant, (f64, f64))>,
    /// Whether what is on the screen is a live reading, and not the
    /// moment gone back to before.
    shown_live: bool,
    /// How often the live view is read.
    refresh: Duration,
    /// How long a job may run, as the collector writing the store has it.
    job_age: f64,
    /// When what a filtered read of jobs took was last given back.
    released: Option<Instant>,
    /// Where the store was when it was last read: what was read of it is
    /// read again only when it has moved.
    seen: Option<[i64; 3]>,
    /// The selected row's history, and what it was read for.
    history_read: Option<(String, Vec<(f64, f64)>)>,
    /// The reading of the records that is under way, or done.
    hunt: Option<Hunt>,
}

/// A reading of the records of processes that ended, back from a moment.
///
/// It is done a page at a time, between the keys: an hour in which a
/// quarter of a million processes ended takes seconds to read, and the
/// screen has what was found so far, and answers, while it is read.
struct Hunt {
    /// What it is a reading for, and up to when: for anything else, it is
    /// begun again.
    filter: String,
    past: Option<f64>,
    span: f64,
    /// As far back as it goes, in microseconds.
    from: i64,
    /// Up to when the next page is, if there is one to read.
    next: Option<i64>,
    /// Up to when it has read, going forward. When now is what is looked
    /// at, what has ended since is read, and the rest is kept.
    newest: i64,
    seen: HashSet<(i64, u64)>,
}

impl Watch {
    fn new(args: &WatchArgs) -> Result<Self> {
        let store = Store::open(
            &crate::place::to_read(args.data_dir.clone())?,
            args.host.as_deref(),
        )?;
        let now = epoch_now();
        let at = match args.at.as_str() {
            "now" => None,
            text => Some(clock::parse(text, now).context("--at")?),
        };
        let mut state = State::new(at, SPACING);
        state.tab = match args.view {
            crate::cli::WatchView::Units => Tab::Units,
            crate::cli::WatchView::Processes => Tab::Processes,
            crate::cli::WatchView::Jobs => Tab::Jobs,
            crate::cli::WatchView::Exits => Tab::Exits,
        };
        let mut live = Live::new()?;
        // The reading the first one on the screen is a difference from.
        live.read();
        Ok(Self {
            store,
            live,
            state,
            snapshot: Snapshot::default(),
            detail: Detail::default(),
            width: 100,
            within: WITHIN * SPACING,
            timeline_read: None,
            shown_live: false,
            refresh: Duration::from_secs(args.refresh),
            job_age: JOB,
            released: None,
            seen: None,
            history_read: None,
            hunt: None,
        })
    }

    /// Whether the store has been written to since it was last read; and
    /// if it has, how far it now reaches, and nothing kept of the last
    /// reading of it.
    fn store_moved(&mut self) -> bool {
        if self.store.reopen_if_written() {
            self.seen = None;
        }
        let version = self.store.version();
        if self.seen == Some(version) {
            return false;
        }
        self.seen = Some(version);
        let reached = self.store.range();
        self.detail.range = reached.map(store::Reached::bounds);
        if let Some(last) = reached.map(|r| r.last) {
            if let Some(age) = job_age(&self.store, last) {
                self.job_age = age;
            }
        }
        self.detail.samples_from = reached.map(|r| r.samples_from);
        self.timeline_read = None;
        self.history_read = None;
        true
    }

    /// Read the moment looked at.
    fn read_moment(&mut self) {
        self.detail.now = epoch_now();
        // Its pace, again where the store has moved, or the moment has.
        if self.store_moved() || !self.state.is_live() {
            self.pace();
        }
        let mut error = None;
        self.shown_live = self.state.at.is_none();
        self.snapshot = match self.state.at {
            None => self.live.now(self.refresh),
            Some(at) => {
                let mut source = self.store.at(at, self.within);
                let snapshot = Snapshot::read(at, &mut source);
                error = source.error;
                snapshot
            }
        };
        self.read_detail();
        if let Some(error) = error {
            self.detail.error = Some(format!("the store could not be read: {error}"));
        }
    }

    /// Keep the store's pace.
    fn pace(&mut self) {
        let until = self
            .state
            .at
            .or(self.detail.range.map(|(_, last)| last))
            .unwrap_or(self.detail.now);
        (self.state.step, self.within) = pace(&self.store, until);
    }

    /// Read the timeline: how busy the host was, and what went wrong,
    /// over a stretch that has the moment looked at in it.
    fn read_timeline(&mut self) {
        let span = self.state.window();
        let last = self.detail.range.map_or(self.detail.now, |(_, last)| last);
        let window = stretch(self.state.at, self.detail.now, last, span);
        // The same stretch of a store that has not moved since is the
        // same timeline.
        let fresh = self.timeline_read.is_some_and(|(_, read)| read == window);
        if fresh {
            return;
        }
        let (timeline, step) = self.store.timeline(window.0, window.1);
        self.detail.timeline = timeline;
        self.detail.timeline_step = step;
        self.detail.incidents = self.store.incidents(window.0, window.1);
        self.detail.window = window;
        self.timeline_read = Some((Instant::now(), window));
    }

    /// Read what goes with the moment: the selected row's history, and
    /// what ran and what ended in the minutes before.
    fn read_detail(&mut self) {
        self.detail.now = epoch_now();
        self.detail.error = None;
        self.read_timeline();
        // Up to the moment looked at; and now, as far as the store goes.
        let until = self
            .state
            .at
            .or(self.detail.range.map(|(_, last)| last))
            .unwrap_or(self.detail.now);

        self.detail.history.clear();
        self.detail.history_of.clear();
        self.detail.history_span = HISTORY;
        self.detail.history_until = until;
        self.detail.step = self.state.step;
        // The quarter of an hour before; and, when something is looked
        // for, as far back as the timeline shows.
        let span = if self.state.is_looking() {
            self.state.window().max(RECENT)
        } else {
            RECENT
        };
        self.detail.reach = span;
        if self.state.tab != Tab::Exits {
            self.hunt = None;
            self.detail.looking = None;
        }
        match self.state.tab {
            Tab::Units | Tab::Processes => {
                let rows = match self.state.tab {
                    Tab::Units => self.state.units(&self.snapshot).len(),
                    _ => self.state.processes(&self.snapshot).len(),
                };
                self.state.clamp(rows);
                if let Some((metric, key, want, title)) = history_of(&self.state, &self.snapshot) {
                    let asked = format!("{metric} {key} {want} {until}");
                    self.detail.history = match &self.history_read {
                        Some((read, history)) if *read == asked => history.clone(),
                        _ => {
                            let history =
                                self.store
                                    .history(metric, key, &want, until - HISTORY, until);
                            self.history_read = Some((asked, history.clone()));
                            history
                        }
                    };
                    self.detail.history_of = title;
                }
            }
            Tab::Jobs => {
                let reach = Reach {
                    until,
                    span,
                    limit: ROWS,
                };
                match self.store.jobs(reach, self.width, &self.state.filter) {
                    Ok(ended) => {
                        // What is running is first, while now is what is
                        // looked at. At any other moment, what was running
                        // then has ended since, or is among these still.
                        let mut jobs = if self.state.is_live() {
                            self.live.jobs(self.job_age, self.width)
                        } else {
                            Vec::new()
                        };
                        jobs.extend(ended);
                        // Figures for the list; the selected row's tree is
                        // read for it alone, and not for two hundred rows.
                        let rows: Vec<&store::Job> = jobs
                            .iter()
                            .filter(|job| self.state.wants(&job.looked_in()))
                            .collect();
                        self.state.select_anchor(rows.iter().map(|job| job.started));
                        self.state.clamp(rows.len());
                        if let Some(selected) = rows.get(self.state.selected()) {
                            let trace = selected.trace.clone();
                            let running = selected.running;
                            if !running && !trace.is_empty() {
                                if let Some(job) = jobs
                                    .iter_mut()
                                    .find(|job| !job.running && job.trace == trace)
                                {
                                    match self.store.job_tree(&trace, self.width) {
                                        Ok((tree, said)) => {
                                            job.tree = tree;
                                            if !said.is_empty() {
                                                job.said = said;
                                            }
                                        }
                                        Err(error) => {
                                            self.detail.error = Some(format!("{error:#}"))
                                        }
                                    }
                                }
                            }
                        }
                        self.detail.jobs = jobs;
                    }
                    Err(error) => self.detail.error = Some(format!("{error:#}")),
                }
                // A read with a filter took in all that every job said, and
                // is worth giving back; two hundred rows without one are
                // not, and every two seconds would be a heap walk each.
                if !self.state.filter.is_empty()
                    && self.released.is_none_or(|at| at.elapsed() >= RELEASE_EVERY)
                {
                    release_freed_memory();
                    self.released = Some(Instant::now());
                }
            }
            Tab::Exits => {
                self.read_exits(until, span);
                let state = &self.state;
                let rows: Vec<f64> = self
                    .detail
                    .exits
                    .iter()
                    .filter(|exit| {
                        state.wants(&[&exit.command, &exit.unit, &exit.status, &exit.user])
                    })
                    .map(|exit| exit.at)
                    .collect();
                self.state.select_anchor(rows);
            }
        }
    }

    /// Read the processes that ended: begin a reading, or, if now is what
    /// is looked at and the reading is the same one, add what has ended
    /// since.
    fn read_exits(&mut self, until: f64, span: f64) {
        let upto = (until * 1e6).floor() as i64;
        let from = upto - (span * 1e6) as i64;
        if self.state.filter.is_empty() {
            // The last to end, and the store stops at a screen's worth.
            self.hunt = None;
            self.detail.looking = None;
            // A screen's worth, which is little to give back: what a
            // reading of pages takes is given back after each page.
            match self.store.exits_latest(from, upto, ROWS) {
                Ok(exits) => self.detail.exits = exits,
                Err(error) => self.detail.error = Some(format!("{error:#}")),
            }
            return;
        }

        let same = self.hunt.as_ref().is_some_and(|hunt| {
            self.state.is_live()
                && hunt.past.is_none()
                && hunt.filter == self.state.filter
                && hunt.span == span
        });
        if same {
            let Some(mut hunt) = self.hunt.take() else {
                return;
            };
            // Since the last look at now: a stretch of seconds.
            let state = &self.state;
            match self
                .store
                .exits_page(hunt.newest, upto, ROWS, &hunt.filter, &|exit| {
                    state.wants(&[&exit.command, &exit.unit, &exit.status, &exit.user])
                }) {
                Ok(page) => {
                    hunt.newest = upto;
                    self.keep(&mut hunt, page.found);
                }
                Err(error) => self.detail.error = Some(format!("{error:#}")),
            }
            self.hunt = Some(hunt);
            return;
        }

        let mut hunt = Hunt {
            filter: self.state.filter.clone(),
            past: self.state.at,
            span,
            from,
            next: Some(upto),
            newest: upto,
            seen: HashSet::new(),
        };
        self.detail.exits.clear();
        // What a record says, the store looks for itself, over all of the
        // stretch at once: the command's name, and how it ended. What it
        // ran in full, and where, and as whom, is read for.
        let said = self.store.exits_saying(&hunt.filter, from, upto, ROWS);
        self.keep(&mut hunt, said);
        self.detail.looking = Some(until);
        self.hunt = Some(hunt);
        // A moment's reading now, so that a screen is drawn full where it
        // can be; the rest between the keys.
        let begun = Instant::now();
        while self.hunt_on() && begun.elapsed() < FIRST_READING {}
    }

    /// Read the next page back, if there is one to read. False when the
    /// reading is over.
    fn hunt_on(&mut self) -> bool {
        let Some(mut hunt) = self.hunt.take() else {
            return false;
        };
        let Some(upto) = hunt.next.take() else {
            self.hunt = Some(hunt);
            return false;
        };
        let state = &self.state;
        match self
            .store
            .exits_page(hunt.from, upto, ROWS, &hunt.filter, &|exit| {
                state.wants(&[&exit.command, &exit.unit, &exit.status, &exit.user])
            }) {
            Ok(page) => {
                self.keep(&mut hunt, page.found);
                // Enough when a screen's worth is found and nothing later
                // than the last of it is still unread.
                let full = self.detail.exits.len() >= ROWS
                    && self
                        .detail
                        .exits
                        .last()
                        .is_some_and(|last| page.reached as f64 / 1e6 <= last.at);
                hunt.next = page.next.filter(|_| !full);
                self.detail.looking = hunt.next.map(|_| page.reached as f64 / 1e6);
            }
            Err(error) => {
                self.detail.error = Some(format!("{error:#}"));
                self.detail.looking = None;
            }
        }
        let going = hunt.next.is_some();
        self.hunt = Some(hunt);
        // A page of records is a fifth of a gigabyte while it is read.
        self.store.release();
        going
    }

    /// Put what was found among what is shown: the last to end first, and
    /// each once.
    fn keep(&mut self, hunt: &mut Hunt, found: Vec<store::Exit>) {
        for exit in found {
            if hunt.seen.insert(((exit.at * 1e6).round() as i64, exit.pid)) {
                self.detail.exits.push(exit);
            }
        }
        self.detail.exits.sort_by(|a, b| b.at.total_cmp(&a.at));
        self.detail.exits.truncate(ROWS);
        // The dedup set is for pages overlapping at one instant: keep only
        // what is shown, not everything scanned past it.
        if hunt.seen.len() > ROWS * 2 {
            let kept: HashSet<(i64, u64)> = self
                .detail
                .exits
                .iter()
                .map(|exit| ((exit.at * 1e6).round() as i64, exit.pid))
                .collect();
            hunt.seen.retain(|key| kept.contains(key));
        }
    }

    /// Read the records through to the end: for a screen that is drawn
    /// once.
    fn settle(&mut self) {
        while self.hunt_on() {}
    }
}

/// What there is to say of a process that has ended, from its record.
fn ended(at: f64, record: &serde_json::Value) -> Vec<(&'static str, String)> {
    let text = |key: &str| record[key].as_str().unwrap_or("").to_string();
    let number = |key: &str| record[key].as_f64();
    let mut lines = Vec::new();
    let mut say = |label: &'static str, value: String| {
        if !value.is_empty() {
            lines.push((label, value));
        }
    };
    say("ran", text("cmdline"));
    say("started as", text("started_as"));
    say("from", text("path"));
    say("in", text("unit"));
    say("as", text("user"));
    if let Some(started) = number("started") {
        say("started", clock::format(started));
    }
    let how = match text("status").as_str() {
        "unknown" => "was gone".to_string(),
        "0" => "exited 0".to_string(),
        code if code.bytes().all(|b| b.is_ascii_digit()) => format!("exited {code}"),
        signal if record["core_dumped"] == true => format!("killed by {signal}, core dumped"),
        signal => format!("killed by {signal}"),
    };
    say(
        "ended",
        format!(
            "{}: {how}, after {}",
            clock::format(at),
            human_duration(number("elapsed_seconds").unwrap_or(0.0))
        ),
    );
    if let Some(cpu) = number("cpu_seconds") {
        let share = number("cpu_pct").map_or(String::new(), |pct| format!(", {pct:.0}% of a CPU"));
        say("cpu", format!("{}{share}", human_duration(cpu)));
    }
    if let Some(peak) = record["peak_rss_bytes"].as_u64() {
        say("peak memory", human_bytes(peak));
    }
    if let (Some(read), Some(written)) = (
        record["io_read_bytes"].as_u64(),
        record["io_write_bytes"].as_u64(),
    ) {
        say(
            "storage",
            format!("read {}, wrote {}", human_bytes(read), human_bytes(written)),
        );
    }
    if let Some(threads) = record["threads"].as_u64().filter(|n| *n > 1) {
        say("threads", threads.to_string());
    }
    if record["forked"] == true {
        say(
            "note",
            "It never called exec: what it ran is what its parent was running.".into(),
        );
    }
    if record["source"] == "sampled" {
        say(
            "note",
            "The kernel's record of its end was not received: these are the figures of the \
             last sweep that saw it."
                .into(),
        );
    }
    lines
}

/// What there is to say of a process that is running, from the kernel.
fn running(root: &ProcRoot, pid: u32, name: &str) -> Option<Vec<(&'static str, String)>> {
    let mut buf = String::new();
    root.read_pid(pid, "stat", &mut buf).ok()?;
    // The same pid, and another process: the one looked for has ended.
    if parse_pid_stat(&buf)?.comm != name {
        return None;
    }
    let described = root.describe(pid, 4096, &mut buf);
    let mut lines = Vec::new();
    for (label, value) in [("ran", described.cmdline), ("from", described.exe)] {
        if !value.is_empty() {
            lines.push((label, value));
        }
    }
    lines.push(("ended", "It is still running.".into()));
    Some(lines)
}

impl Watch {
    /// Go to the moment of the selected row: when the process ended, or
    /// when the job began.
    fn go(&mut self) {
        // Clamp a stale selection before indexing the freshly filtered
        // list: the filter or the moment may have changed since it moved.
        match self.state.tab {
            Tab::Exits => {
                let rows: Vec<&store::Exit> = self
                    .detail
                    .exits
                    .iter()
                    .filter(|exit| {
                        self.state
                            .wants(&[&exit.command, &exit.unit, &exit.status, &exit.user])
                    })
                    .collect();
                self.state.clamp(rows.len());
            }
            Tab::Jobs => {
                let rows = self
                    .detail
                    .jobs
                    .iter()
                    .filter(|job| self.state.wants(&job.looked_in()))
                    .count();
                self.state.clamp(rows);
            }
            Tab::Units | Tab::Processes => {}
        }
        let selected = self.state.selected();
        let at = match self.state.tab {
            Tab::Exits => self
                .detail
                .exits
                .iter()
                .filter(|exit| {
                    self.state
                        .wants(&[&exit.command, &exit.unit, &exit.status, &exit.user])
                })
                .nth(selected)
                .map(|exit| exit.at),
            Tab::Jobs => self
                .detail
                .jobs
                .iter()
                .filter(|job| self.state.wants(&job.looked_in()))
                .nth(selected)
                .map(|job| job.started),
            Tab::Units | Tab::Processes => None,
        };
        match at {
            Some(at) => self.state.go_to(at, self.detail.range),
            None => {
                self.state.message =
                    Some("An exit or a job has a moment to go to: views 3 and 4.".into())
            }
        }
    }

    /// Open the selected row.
    fn open(&mut self) {
        match self.state.tab {
            Tab::Units => {
                let rows = self.state.units(&self.snapshot);
                if let Some(unit) = rows.get(self.state.selected()) {
                    let unit = unit.name.clone();
                    self.state.enter(unit);
                }
            }
            Tab::Processes => {
                let rows = self.state.processes(&self.snapshot);
                let Some(process) = rows.get(self.state.selected()) else {
                    return;
                };
                let pid: u32 = process.pid.parse().unwrap_or(0);
                let mut lines = vec![];
                if !process.unit.is_empty() {
                    lines.push(("in", process.unit.clone()));
                }
                lines.push(("as", process.user.clone()));
                // How it ended, if it has since the moment looked at; and
                // what it is running, if it has not.
                let from = self.state.at.unwrap_or(self.detail.now);
                let known = match self.store.record(&process.comm, u64::from(pid), from) {
                    Some((at, record)) => ended(at, &record),
                    None => {
                        running(&ProcRoot::default(), pid, &process.comm).unwrap_or_else(|| {
                            vec![(
                                "ended",
                                "It has ended, and its record is not in the store yet.".into(),
                            )]
                        })
                    }
                };
                // What its record says of where and as whom is later, and
                // is what is kept.
                lines.retain(|(label, _)| !known.iter().any(|(other, _)| other == label));
                let ran: Vec<_> = known.iter().filter(|(l, _)| *l == "ran").cloned().collect();
                let rest = known.into_iter().filter(|(l, _)| *l != "ran");
                let lines = ran.into_iter().chain(lines).chain(rest).collect();
                self.detail.inspected = Some((process.name.clone(), lines));
                self.state.inspecting = true;
            }
            Tab::Exits => {
                let exit = self
                    .detail
                    .exits
                    .iter()
                    .filter(|exit| {
                        self.state
                            .wants(&[&exit.command, &exit.unit, &exit.status, &exit.user])
                    })
                    .nth(self.state.selected());
                let Some(exit) = exit else {
                    return;
                };
                if let Some((at, record)) = self.store.record(&exit.name, exit.pid, exit.at - 1.0) {
                    self.detail.inspected =
                        Some((format!("{}[{}]", exit.name, exit.pid), ended(at, &record)));
                    self.state.inspecting = true;
                }
            }
            Tab::Jobs => {}
        }
    }
}

/// Put the terminal back as it was, whatever happens.
struct Restore;

/// Take the terminal: keys as they are pressed, on a screen of its own.
fn take_terminal() -> Result<()> {
    enable_raw_mode().context("take the terminal")?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    Ok(())
}

/// Ctrl-Z, which raw mode turns into a key: give the terminal back, stop
/// as the shell expects, and take it again when continued.
fn suspend(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    drop(Restore);
    // SAFETY: raise has no preconditions; SIGTSTP's default action stops
    // the process, and the call returns when it is continued.
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
    take_terminal()?;
    terminal.clear()?;
    Ok(())
}

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub fn watch(args: &WatchArgs) -> Result<()> {
    if args.refresh < 1 {
        bail!("--refresh is a number of seconds, and at least one");
    }
    let mut watch = Watch::new(args)?;
    if let Some(size) = &args.print {
        return print(&mut watch, size);
    }
    if !io::stdout().is_terminal() {
        bail!("not a terminal: `watch --print` draws the screen once, as text");
    }

    // Told to stop, or its terminal gone: the loop ends, and the terminal
    // is put back as it was, not left in raw mode.
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ] {
        signal_hook::flag::register(signal, Arc::clone(&stop)).context("install signal handler")?;
    }

    let _restore = Restore;
    take_terminal()?;
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        drop(Restore);
        hook(panic);
    }));
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    let refresh = Duration::from_secs(args.refresh);
    // The first reading on the screen is the second taken: a moment's
    // wait gives it an interval to have rates over.
    std::thread::sleep(Duration::from_millis(500));
    watch.read_moment();
    let mut read_at = Instant::now();

    while !watch.state.quit && !stop.load(Ordering::Relaxed) {
        watch.width = usize::from(terminal.size()?.width)
            .saturating_sub(40)
            .max(40);
        terminal.draw(|frame| {
            draw(frame, &mut watch.state, &watch.snapshot, &watch.detail);
        })?;

        // While the records are being read, a key is looked for and not
        // waited for.
        let wait = if watch.detail.looking.is_some() {
            Duration::ZERO
        } else if watch.state.is_live() {
            refresh
                .saturating_sub(read_at.elapsed())
                .max(Duration::from_millis(20))
        } else {
            Duration::from_secs(1)
        };
        if event::poll(wait)? {
            // Every key that is waiting, before anything is read: holding
            // an arrow down goes through time without reading each moment
            // passed on the way.
            let mut changed = Changed::Nothing;
            while event::poll(Duration::ZERO)? {
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Release {
                        continue;
                    }
                    if key.code == KeyCode::Char('z')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        suspend(&mut terminal)?;
                        if changed == Changed::Nothing {
                            changed = Changed::View;
                        }
                        continue;
                    }
                    match watch.state.key(key, epoch_now(), watch.detail.range) {
                        Changed::Moment => changed = Changed::Moment,
                        Changed::Selection if changed != Changed::Moment => {
                            changed = Changed::Selection
                        }
                        Changed::View if changed == Changed::Nothing => changed = Changed::View,
                        Changed::Go => {
                            watch.go();
                            changed = Changed::Moment;
                        }
                        Changed::Open => {
                            watch.open();
                            // Into a unit is into another view, with
                            // another row's history to read.
                            changed = Changed::Moment;
                        }
                        _ => {}
                    }
                }
            }
            if changed == Changed::Selection {
                // The moment is the one read: only what goes with the row.
                watch.read_detail();
            } else if changed == Changed::Moment {
                if watch.state.is_live() && watch.shown_live && read_at.elapsed() < refresh {
                    // Now has been read already; only what goes with it
                    // has changed.
                    watch.read_detail();
                } else {
                    watch.read_moment();
                    read_at = Instant::now();
                }
            }
        } else if watch.state.is_live() && read_at.elapsed() >= refresh {
            watch.read_moment();
            read_at = Instant::now();
        } else if watch.hunt_on() {
            // The next slice is read, and the screen drawn with it.
        } else if watch.state.is_live() {
            // Between a reading that has just ended and the next look at
            // now.
        } else {
            // A moment in the past does not change. How long ago it was
            // does, and how far the store goes.
            watch.detail.now = epoch_now();
            watch.store_moved();
        }
    }
    Ok(())
}

/// Draw the screen once, as text: for a script, or for where there is no
/// terminal to draw on.
fn print(watch: &mut Watch, size: &str) -> Result<()> {
    let (width, height) = size
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
        .filter(|(w, h)| *w >= 40 && *h >= 12)
        .with_context(|| {
            format!("{size:?} is not a size: expected WIDTHxHEIGHT, at least 40x12")
        })?;
    watch.width = usize::from(width).saturating_sub(40).max(40);
    if watch.state.is_live() {
        std::thread::sleep(Duration::from_secs(1));
    }
    watch.read_moment();
    watch.settle();

    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    terminal.draw(|frame| {
        draw(frame, &mut watch.state, &watch.snapshot, &watch.detail);
    })?;
    let buffer = terminal.backend().buffer();
    for row in buffer.content.chunks(usize::from(width)) {
        let line: String = row.iter().map(|cell| cell.symbol()).collect();
        println!("{}", line.trim_end());
    }
    Ok(())
}
