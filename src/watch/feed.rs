//! What the viewer shows, for a program that draws it some other way.
//!
//! A line of JSON goes out for each reading: now, every few seconds, or
//! the moment gone back to, once. A line of JSON comes in for what to look
//! at. It ends when its input does, so that it does not outlive what
//! started it.
//!
//! The store is not needed for now. One that is not there, or not this
//! user's to read, is said to be, and is looked for again.

use std::io::{self, BufRead, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

use crate::cli::{FeedArgs, WatchView};
use crate::sink::embedded::{is_owned, release_freed_memory, METRICS_DB};
use crate::taskstats::epoch_now;

use super::data::{Process, Snapshot, System, Unit};
use super::state::{Sort, State, Tab};
use super::store::{Exit, Job, Reach, Reached, Store, SPACING};
use super::{job_age, pace, stretch, Live, JOB, RECENT, WITHIN};

/// The version of what is written. A field may be added without it
/// changing.
const VERSION: u64 = 1;
/// The most rows a reading can be asked for.
const MOST_ROWS: usize = 500;
/// How much of a command line is sent, in characters.
const WIDTH: usize = 300;
/// How often a store that is not there is looked for.
const LOOK_AGAIN: Duration = Duration::from_secs(10);
/// How long the records are read for what is looked for, before what was
/// found so far is sent.
const READING: Duration = Duration::from_millis(1500);

/// What is asked for, in one line.
#[derive(Debug, Default, PartialEq)]
struct Ask {
    /// Sent back with the readings that answer it.
    seq: Option<u64>,
    /// A moment, as `--at` takes it.
    at: Option<String>,
    /// So many seconds forward, or back.
    shift: Option<f64>,
    /// So many samples forward, or back.
    step: Option<f64>,
    tab: Option<Tab>,
    sort: Option<Sort>,
    filter: Option<String>,
    /// The unit whose processes are the only ones shown, or none.
    unit: Option<Option<String>>,
    sums: Option<bool>,
    rows: Option<usize>,
    window: Option<f64>,
    /// A job, whose tree is to be sent.
    tree: Option<Vec<u8>>,
}

impl Ask {
    /// Something that is not understood is refused whole: half of what was
    /// asked for is not what was asked for.
    fn parse(line: &str) -> Result<Self, String> {
        let Ok(Value::Object(fields)) = serde_json::from_str(line) else {
            return Err("expected a JSON object on a line".into());
        };
        let mut ask = Ask::default();
        for (key, value) in &fields {
            let wrong = |expected: &str| format!("{key}: expected {expected}");
            let number = || {
                value
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| wrong("a number"))
            };
            let text = || value.as_str().ok_or_else(|| wrong("a text"));
            match key.as_str() {
                "seq" => ask.seq = Some(value.as_u64().ok_or_else(|| wrong("a whole number"))?),
                "at" => {
                    ask.at = Some(match value {
                        Value::Null => "now".into(),
                        Value::String(text) => text.clone(),
                        // What `--at` takes as epoch seconds is whole.
                        _ => format!("{:.0}", number()?.floor()),
                    })
                }
                "shift" => ask.shift = Some(number()?),
                "step" => ask.step = Some(number()?),
                "tab" => {
                    ask.tab = Some(match text()? {
                        "units" => Tab::Units,
                        "processes" => Tab::Processes,
                        "jobs" => Tab::Jobs,
                        "exits" => Tab::Exits,
                        _ => return Err(wrong("units, processes, jobs, or exits")),
                    })
                }
                "sort" => {
                    ask.sort = Some(match text()? {
                        "cpu" => Sort::Cpu,
                        "memory" => Sort::Memory,
                        "io" => Sort::Io,
                        "name" => Sort::Name,
                        _ => return Err(wrong("cpu, memory, io, or name")),
                    })
                }
                "filter" => ask.filter = Some(text()?.to_string()),
                "unit" => {
                    ask.unit = Some(match value {
                        Value::Null => None,
                        _ => Some(text()?.to_string()),
                    })
                }
                "sums" => ask.sums = Some(value.as_bool().ok_or_else(|| wrong("true or false"))?),
                "rows" => {
                    let rows = value.as_u64().ok_or_else(|| wrong("a whole number"))?;
                    ask.rows = Some((rows as usize).clamp(1, MOST_ROWS));
                }
                "window" => ask.window = Some(number()?),
                "tree" => ask.tree = Some(from_hex(text()?).ok_or_else(|| wrong("a job's trace"))?),
                _ => return Err(format!("{key}: not something to ask for")),
            }
        }
        Ok(ask)
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.is_empty()
        || !text.len().is_multiple_of(2)
        || !text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

fn tab_name(tab: Tab) -> &'static str {
    match tab {
        Tab::Units => "units",
        Tab::Processes => "processes",
        Tab::Jobs => "jobs",
        Tab::Exits => "exits",
    }
}

fn sort_name(sort: Sort) -> &'static str {
    match sort {
        Sort::Cpu => "cpu",
        Sort::Memory => "memory",
        Sort::Io => "io",
        Sort::Name => "name",
    }
}

fn system(system: &System) -> Value {
    json!({
        "load": system.load,
        "cpu": system.cpu_busy,
        "cpu_user": system.cpu_user,
        "cpu_system": system.cpu_system,
        "cpu_iowait": system.cpu_iowait,
        "mem_used": system.mem_used,
        "mem_total": system.mem_total,
        "swap_used": system.swap_used,
        "swap_total": system.swap_total,
        "io_read": system.io_read,
        "io_write": system.io_write,
        "net_rx": system.net_rx,
        "net_tx": system.net_tx,
        "tasks": system.tasks,
        "temp": system.temp,
        "power": system.power,
        "pressure": system.pressure,
    })
}

fn unit(unit: &Unit) -> Value {
    json!({
        "name": unit.name,
        "cpu": unit.cpu,
        "memory": unit.memory,
        "processes": unit.processes,
        "tasks": unit.tasks,
        "read": unit.read,
        "write": unit.write,
    })
}

fn process(process: &Process) -> Value {
    json!({
        "name": process.name,
        "comm": process.comm,
        "pid": process.pid.parse::<u64>().ok(),
        "user": process.user,
        "unit": process.unit,
        "cpu": process.cpu,
        "memory": process.memory(),
        "threads": process.threads,
        "read": process.read,
        "write": process.write,
        "cpu_seconds": process.cpu_seconds,
    })
}

fn exit(exit: &Exit) -> Value {
    json!({
        "at": exit.at,
        "comm": exit.name,
        "pid": exit.pid,
        "user": exit.user,
        "unit": exit.unit,
        "status": exit.status,
        "level": exit.level,
        "elapsed": exit.elapsed,
        "cpu_seconds": exit.cpu,
        "peak_rss": exit.peak_rss,
        "command": crate::text::shorten(&exit.command, WIDTH),
    })
}

fn job(job: &Job) -> Value {
    json!({
        "started": job.started,
        "duration": job.duration,
        "cpu_seconds": job.cpu,
        "processes": job.processes,
        "failed": job.failed,
        "unit": job.unit,
        "command": job.command,
        "running": job.running,
        // One that is running is not in the store, and has no tree there.
        "trace": (!job.running && !job.trace.is_empty()).then(|| to_hex(&job.trace)),
    })
}

/// What was read of the records or the jobs, and what for: read again only
/// for something else, or when the store has moved.
struct Read<T> {
    asked: (String, Option<f64>, f64, usize),
    rows: Vec<T>,
    /// Whether all there was to read was read.
    complete: bool,
}

struct Feed<'a> {
    args: &'a FeedArgs,
    store: Option<Store>,
    /// Where the store is, if it is known.
    dir: Option<std::path::PathBuf>,
    /// Why there is no store.
    missing: Option<String>,
    looked_at: Option<Instant>,
    live: Live,
    state: State,
    seq: u64,
    rows: usize,
    within: f64,
    job_age: f64,
    seen: Option<[i64; 3]>,
    reached: Option<Reached>,
    /// The stretch of the timeline that was last sent.
    sent: Option<(f64, f64)>,
    /// Whether the store was said to be being written, when last said.
    recording: bool,
    exits: Option<Read<Exit>>,
    jobs: Option<Read<Job>>,
}

impl<'a> Feed<'a> {
    fn new(args: &'a FeedArgs) -> Result<Self> {
        let mut state = State::new(None, SPACING);
        state.tab = match args.view {
            WatchView::Units => Tab::Units,
            WatchView::Processes => Tab::Processes,
            WatchView::Jobs => Tab::Jobs,
            WatchView::Exits => Tab::Exits,
        };
        Ok(Self {
            args,
            store: None,
            dir: None,
            missing: None,
            looked_at: None,
            live: Live::new()?,
            state,
            seq: 0,
            rows: args.rows.clamp(1, MOST_ROWS),
            within: WITHIN * SPACING,
            job_age: JOB,
            seen: None,
            reached: None,
            sent: None,
            recording: false,
            exits: None,
            jobs: None,
        })
    }

    /// Look for the store, if there is none yet and it is time to.
    fn find_store(&mut self) {
        if self.store.is_some() || self.looked_at.is_some_and(|at| at.elapsed() < LOOK_AGAIN) {
            return;
        }
        self.looked_at = Some(Instant::now());
        let found = crate::place::to_read(self.args.data_dir.clone()).and_then(|dir| {
            let store = Store::open(&dir, self.args.host.as_deref())?;
            Ok((dir, store))
        });
        match found {
            Ok((dir, store)) => {
                self.store = Some(store);
                self.dir = Some(dir);
                self.missing = None;
            }
            Err(error) => self.missing = Some(format!("{error:#}")),
        }
    }

    fn range(&self) -> Option<(f64, f64)> {
        self.reached.map(Reached::bounds)
    }

    /// Whether the store has been written to since it was last read. If it
    /// has, nothing that was read of it is kept.
    fn store_moved(&mut self) -> bool {
        self.find_store();
        let Some(store) = &mut self.store else {
            return false;
        };
        if store.reopen_if_written() {
            self.seen = None;
        }
        let version = store.version();
        if self.seen == Some(version) {
            return false;
        }
        self.seen = Some(version);
        self.reached = store.range();
        if let Some(age) = self.reached.and_then(|r| job_age(store, r.last)) {
            self.job_age = age;
        }
        self.sent = None;
        self.exits = None;
        self.jobs = None;
        true
    }

    /// Do what is asked. What a moment cannot be is said with the reading.
    fn take(&mut self, ask: Ask) {
        self.state.message = None;
        if let Some(seq) = ask.seq {
            self.seq = seq;
        }
        if let Some(tab) = ask.tab {
            self.state.tab = tab;
        }
        match ask.unit {
            Some(Some(unit)) => self.state.enter(unit),
            Some(None) => self.state.within = None,
            None => {}
        }
        if let Some(sort) = ask.sort {
            self.state.sort = sort;
        }
        if let Some(filter) = ask.filter {
            self.state.filter = filter;
        }
        if let Some(sums) = ask.sums {
            self.state.sums = sums;
        }
        if let Some(rows) = ask.rows {
            self.rows = rows;
        }
        if let Some(window) = ask.window {
            self.state.set_window(window);
        }
        let range = self.range();
        match ask.at.as_deref() {
            Some("now") => self.state.at = None,
            Some(text) => {
                self.state.go(text, epoch_now(), range);
            }
            None => {}
        }
        let by = ask.shift.unwrap_or(0.0) + ask.step.unwrap_or(0.0) * self.state.step;
        if by != 0.0 {
            self.state.shift(by, range);
        }
    }

    /// A reading of the moment looked at, as it is sent.
    fn reading(&mut self) -> Value {
        let moved = self.store_moved();
        let now = epoch_now();
        let last = self.reached.map(|r| r.last);
        if let Some(store) = self
            .store
            .as_ref()
            .filter(|_| moved || !self.state.is_live())
        {
            let until = self.state.at.or(last).unwrap_or(now);
            (self.state.step, self.within) = pace(store, until);
        }

        let mut error = None;
        let snapshot = match (self.state.at, &self.store) {
            (Some(at), Some(store)) => {
                let mut source = store.at(at, self.within);
                let snapshot = Snapshot::read(at, &mut source);
                error = source.error;
                snapshot
            }
            _ => {
                self.state.at = None;
                self.live.now(Duration::from_secs(self.args.refresh))
            }
        };

        let (rows, total, complete) = match self.rows_of(&snapshot, now) {
            Ok(rows) => rows,
            Err(failed) => {
                error.get_or_insert(format!("{failed:#}"));
                (Vec::new(), 0, true)
            }
        };
        let mut reading = json!({
            "type": "reading",
            "v": VERSION,
            "seq": self.seq,
            "live": self.state.is_live(),
            "at": snapshot.at,
            "now": now,
            "empty": snapshot.is_empty(),
            "step": self.state.step,
            "system": system(&snapshot.system),
            "tab": tab_name(self.state.tab),
            "sort": sort_name(self.state.sort),
            "filter": self.state.filter,
            "unit": self.state.within,
            "rows": rows,
            "total": total,
            "complete": complete,
            "store": self.store_said(),
            "message": self.state.message,
            "error": error,
        });
        if let Some(timeline) = self.timeline(now) {
            reading["timeline"] = timeline;
        }
        reading
    }

    /// Whether a collector is writing the store, whoever runs it.
    fn is_recording(&self) -> bool {
        self.dir
            .as_ref()
            .is_some_and(|dir| is_owned(&dir.join(METRICS_DB)))
    }

    /// Whether there is anything to say that was not said with the last
    /// reading. Now is always another moment; one in the past is the same
    /// one, and what changes is how far the store goes, and whether it is
    /// being written.
    fn has_news(&mut self) -> bool {
        self.state.is_live() || self.store_moved() || self.is_recording() != self.recording
    }

    fn store_said(&mut self) -> Value {
        self.recording = self.is_recording();
        json!({
            "dir": self.dir.as_ref().map(|dir| dir.display().to_string()),
            "missing": self.missing,
            "recording": self.recording,
            "first": self.reached.map(|r| r.first),
            "last": self.reached.map(|r| r.last),
            "samples_from": self.reached.map(|r| r.samples_from),
        })
    }

    /// The timeline, if it is not the one that was sent last.
    fn timeline(&mut self, now: f64) -> Option<Value> {
        let store = self.store.as_ref()?;
        let last = self.reached?.last;
        let window = stretch(self.state.at, now, last, self.state.window());
        if self.sent == Some(window) {
            return None;
        }
        let (points, step) = store.timeline(window.0, window.1);
        let incidents: Vec<Value> = store
            .incidents(window.0, window.1)
            .iter()
            .map(|incident| json!([incident.at, incident.error]))
            .collect();
        self.sent = Some(window);
        Some(json!({
            "from": window.0,
            "to": window.1,
            "step": step,
            "points": points,
            "incidents": incidents,
        }))
    }

    /// The rows of the view, how many there are of them, and whether that
    /// is all of them.
    fn rows_of(&mut self, snapshot: &Snapshot, now: f64) -> Result<(Vec<Value>, usize, bool)> {
        let most = self.rows;
        match self.state.tab {
            Tab::Units => {
                let rows = self.state.units(snapshot);
                let sent = rows.iter().take(most).map(|row| unit(row)).collect();
                Ok((sent, rows.len(), true))
            }
            Tab::Processes => {
                let rows = self.state.processes(snapshot);
                let sent = rows.iter().take(most).map(|row| process(row)).collect();
                Ok((sent, rows.len(), true))
            }
            Tab::Exits => {
                self.read_exits(now)?;
                let Some(read) = &self.exits else {
                    return Ok((Vec::new(), 0, true));
                };
                let sent = read.rows.iter().take(most).map(exit).collect();
                Ok((sent, read.rows.len(), read.complete))
            }
            Tab::Jobs => {
                self.read_jobs(now)?;
                // What is running is first, while now is what is looked at.
                let mut rows: Vec<Value> = Vec::new();
                if self.state.is_live() {
                    rows.extend(
                        self.live
                            .jobs(self.job_age, WIDTH)
                            .iter()
                            .filter(|row| self.state.wants(&row.looked_in()))
                            .map(job),
                    );
                }
                if let Some(read) = &self.jobs {
                    rows.extend(read.rows.iter().map(job));
                }
                let total = rows.len();
                rows.truncate(most);
                Ok((rows, total, true))
            }
        }
    }

    /// What the records are read for: what is looked for, the moment, how
    /// far back, and how many.
    fn asked(&self) -> (String, Option<f64>, f64, usize) {
        let span = if self.state.is_looking() {
            self.state.window().max(RECENT)
        } else {
            RECENT
        };
        (self.state.filter.clone(), self.state.at, span, self.rows)
    }

    fn read_exits(&mut self, now: f64) -> Result<()> {
        let asked = self.asked();
        if self.exits.as_ref().is_some_and(|read| read.asked == asked) {
            return Ok(());
        }
        let Some(store) = &self.store else {
            return Ok(());
        };
        let (_, at, span, most) = &asked;
        let upto = (at.unwrap_or(now) * 1e6).floor() as i64;
        let from = upto - (span * 1e6) as i64;
        let state = &self.state;
        let (rows, complete) = if state.is_looking() {
            // What a record says the store looks for itself, over all of
            // the stretch; the rest is read for, a page at a time.
            let mut rows = store.exits_saying(&state.filter, from, upto, *most);
            let wanted =
                |exit: &Exit| state.wants(&[&exit.command, &exit.unit, &exit.status, &exit.user]);
            let begun = Instant::now();
            let mut next = Some(upto);
            while let Some(upto) = next.filter(|_| begun.elapsed() < READING) {
                let page = store.exits_page(from, upto, *most, &state.filter, &wanted)?;
                rows.extend(page.found);
                next = page.next;
            }
            store.release();
            rows.sort_by(|a, b| b.at.total_cmp(&a.at).then(a.pid.cmp(&b.pid)));
            rows.dedup_by(|a, b| a.at == b.at && a.pid == b.pid);
            rows.truncate(*most);
            (rows, next.is_none())
        } else {
            (store.exits_latest(from, upto, *most)?, true)
        };
        self.exits = Some(Read {
            asked,
            rows,
            complete,
        });
        Ok(())
    }

    fn read_jobs(&mut self, now: f64) -> Result<()> {
        let asked = self.asked();
        if self.jobs.as_ref().is_some_and(|read| read.asked == asked) {
            return Ok(());
        }
        let Some(store) = &self.store else {
            return Ok(());
        };
        let (filter, at, span, most) = &asked;
        let reach = Reach {
            until: at.unwrap_or(now),
            span: *span,
            limit: *most,
        };
        let rows = store.jobs(reach, WIDTH, filter)?;
        if !filter.is_empty() {
            release_freed_memory();
        }
        self.jobs = Some(Read {
            asked,
            rows,
            complete: true,
        });
        Ok(())
    }

    /// The processes of one job, drawn as the tree they were.
    fn tree(&self, trace: &[u8]) -> Value {
        let mut said = Map::new();
        said.insert("type".into(), "tree".into());
        said.insert("v".into(), VERSION.into());
        said.insert("seq".into(), self.seq.into());
        said.insert("trace".into(), to_hex(trace).into());
        let tree = match &self.store {
            Some(store) => store.job_tree(trace, WIDTH).map(|(lines, _)| lines),
            None => Ok(Vec::new()),
        };
        match tree {
            Ok(lines) => said.insert("lines".into(), lines.into()),
            Err(error) => said.insert("error".into(), format!("{error:#}").into()),
        };
        Value::Object(said)
    }
}

fn send(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

fn refuse(why: &str) -> Value {
    json!({ "type": "refused", "v": VERSION, "error": why })
}

/// The lines that come in, as they do. The channel closes when they end.
fn lines() -> Receiver<String> {
    let (lines, taken) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    taken
}

pub fn feed(args: &FeedArgs) -> Result<()> {
    if args.refresh < 1 {
        bail!("--refresh is a number of seconds, and at least one");
    }
    let refresh = Duration::from_secs(args.refresh);
    let asked = lines();
    let mut feed = Feed::new(args)?;
    send(&feed.reading())?;
    let mut read_at = Instant::now();

    loop {
        let first = match asked.recv_timeout(refresh.saturating_sub(read_at.elapsed())) {
            Ok(line) => Some(line),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // All that is waiting, before anything is read: a timeline dragged
        // along is a moment for every pixel, and only the last is wanted.
        let waiting = std::iter::from_fn(|| asked.try_recv().ok());
        let mut trees = Vec::new();
        let mut moved = false;
        for line in first.into_iter().chain(waiting) {
            match Ask::parse(&line) {
                Ok(mut ask) => {
                    trees.extend(ask.tree.take());
                    if ask != Ask::default() {
                        feed.take(ask);
                        moved = true;
                    }
                }
                Err(why) => send(&refuse(&why))?,
            }
        }
        if let Some(trace) = trees.last() {
            send(&feed.tree(trace))?;
        }
        let due = read_at.elapsed() >= refresh;
        if moved || (due && feed.has_news()) {
            send(&feed.reading())?;
            read_at = Instant::now();
        } else if due {
            read_at = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_asked_for_is_read_from_a_line() {
        let ask = Ask::parse(
            r#"{"seq":7,"at":1790000000.9,"step":-1,"tab":"exits","sort":"io","unit":null,"rows":9000}"#,
        )
        .unwrap();
        assert_eq!(
            ask,
            Ask {
                seq: Some(7),
                at: Some("1790000000".into()),
                step: Some(-1.0),
                tab: Some(Tab::Exits),
                sort: Some(Sort::Io),
                unit: Some(None),
                rows: Some(MOST_ROWS),
                ..Ask::default()
            }
        );
        assert_eq!(
            Ask::parse(r#"{"at":null}"#).unwrap().at.as_deref(),
            Some("now")
        );
        assert_eq!(
            Ask::parse(r#"{"at":"-15m"}"#).unwrap().at.as_deref(),
            Some("-15m")
        );
    }

    #[test]
    fn what_is_not_understood_is_refused_and_says_what() {
        for (line, says) in [
            ("now", "JSON object"),
            ("[1]", "JSON object"),
            (r#"{"tab":"cpu"}"#, "tab"),
            (r#"{"rows":-1}"#, "rows"),
            (r#"{"shift":"back"}"#, "shift"),
            (r#"{"tree":"abc"}"#, "tree"),
            (r#"{"tree":"é1"}"#, "tree"),
            (r#"{"kill":1}"#, "kill"),
        ] {
            let why = Ask::parse(line).unwrap_err();
            assert!(why.contains(says), "{line}: {why}");
        }
    }

    #[test]
    fn a_trace_is_the_same_there_and_back() {
        let trace = [0, 1, 0xab, 0xff];
        assert_eq!(to_hex(&trace), "0001abff");
        assert_eq!(from_hex("0001abff").as_deref(), Some(&trace[..]));
    }

    #[test]
    fn a_process_is_sent_with_the_memory_the_viewer_shows() {
        let sent = process(&Process {
            name: "caddy[200]".into(),
            pid: "200".into(),
            rss: Some(80.0),
            private: Some(30.0),
            ..Process::default()
        });
        assert_eq!(sent["pid"], 200);
        assert_eq!(sent["memory"], 30.0);
        assert_eq!(sent["cpu"], Value::Null);
    }
}
