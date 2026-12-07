//! Reading a local store back: the processes of a past moment, and the
//! accounting records of those that ended.
//!
//! These read what has been flushed. A collector that is running holds up
//! to a flush interval of samples in memory that are not visible here yet.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::types::Value as Sql;
use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use serde_json::Value;

use crate::accounting::{human_bytes, human_duration};
use crate::cli::{ExitsArgs, SummaryBy, TopArgs, TopSort, TreesArgs};
use crate::clock;
use crate::lineage::hex;
use crate::place;
use crate::sink::embedded::{
    self, LOGS_DB, LOGS_TABLE, METRICS_DB, METRICS_TABLE, TRACES_DB, TRACES_TABLE,
};
use crate::taskstats::epoch_now;
use crate::text::printable;

pub(crate) fn open(dir: &Path, name: &str) -> Result<Connection> {
    Ok(open_as(dir, name)?.0)
}

/// A database of a store, opened to read, and whether it was opened as
/// immutable: as it stood, with no collector writing it, and blind to
/// what one that starts later writes.
pub(crate) fn open_as(dir: &Path, name: &str) -> Result<(Connection, bool)> {
    let path = dir.join(name);
    match path.try_exists() {
        Ok(true) => {}
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => bail!(
            "{} is not this user's to read: a store is its owner's, and its \
             group's when its directory lets the group in",
            dir.display()
        ),
        _ => bail!(
            "{} does not exist: is {} a store's directory?",
            path.display(),
            dir.display()
        ),
    }
    // Without the owner lease: a reader takes nothing from the collector.
    let mut immutable = false;
    let connection = match read_only(&path, false) {
        Ok(connection) => connection,
        // A WAL database is read through an index of its log, which SQLite
        // makes beside it and removes when the last writer closes. A reader
        // that may not write in the directory, a member of the store's group
        // or a read-only mount, cannot make it again; with no one writing,
        // the database is all there is, and may be read as it stands.
        Err(error) if !embedded::is_owned(&path) => {
            immutable = true;
            read_only(&path, true).map_err(|_| error)?
        }
        Err(error) => return Err(error),
    };
    timeless_ext::register_telemetry(&connection)
        .map_err(|error| anyhow::anyhow!("register the timeless engine: {error}"))?;
    Ok((connection, immutable))
}

/// Open a database for reading, and read from it: SQLite opens lazily,
/// and only a read says whether it can be read.
fn read_only(path: &Path, immutable: bool) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = if immutable {
        let escaped = path
            .to_string_lossy()
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        Connection::open_with_flags(
            format!("file:{escaped}?immutable=1"),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
    } else {
        Connection::open_with_flags(path, flags)
    }
    .with_context(|| format!("open {}", path.display()))?;
    connection.execute_batch("PRAGMA busy_timeout = 5000;")?;
    connection
        .query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
            row.get::<_, i64>(0)
        })
        .with_context(|| format!("read {}", path.display()))?;
    Ok(connection)
}

/// The latest value of every series of `metric` within the window, keyed
/// by the value of `key` among its labels.
fn latest(
    connection: &Connection,
    metric: &str,
    key: &str,
    host: Option<&str>,
    start: i64,
    stop: i64,
) -> Result<HashMap<String, (Value, f64)>> {
    let filter = host.map(|host| serde_json::json!({ "host": host }).to_string());
    let mut statement = connection
        .prepare_cached("SELECT labels, value FROM timeless_latest(?1, ?2, ?3, ?4, ?5)")?;
    let rows = statement.query_map(
        rusqlite::params![METRICS_TABLE, metric, filter, start, stop],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?)),
    )?;
    let mut out = HashMap::new();
    for row in rows {
        let (labels, value) = row?;
        let labels: Value = serde_json::from_str(&labels)?;
        let id = format!(
            "{}\u{0}{}",
            labels["host"].as_str().unwrap_or(""),
            labels[key].as_str().unwrap_or("")
        );
        out.insert(id, (labels, value));
    }
    Ok(out)
}

fn single(
    connection: &Connection,
    metric: &str,
    host: Option<&str>,
    start: i64,
    stop: i64,
) -> Option<f64> {
    let values = latest(connection, metric, "cpu", host, start, stop).ok()?;
    // Series without the label, or the total among those with it.
    values
        .values()
        .find(|(labels, _)| {
            labels
                .get("cpu")
                .is_none_or(|cpu| cpu.as_str() == Some("all"))
        })
        .map(|(_, value)| *value)
}

pub fn top(args: &TopArgs) -> Result<()> {
    let now = epoch_now();
    let at = clock::parse(&args.at, now).context("--at")?;
    let within = clock::parse_span(&args.within).context("--within")?;
    let (start, stop) = ((at - within).floor() as i64, at.ceil() as i64);
    let host = args.host.as_deref();
    let dir = place::to_read(args.data_dir.clone())?;
    let connection = open(&dir, METRICS_DB)?;

    let cpu = latest(&connection, "proc_cpu_pct", "proc", host, start, stop)?;
    if cpu.is_empty() {
        bail!(
            "no process samples in {} between {} and {}.\n\
             Samples become visible when the collector flushes, once a minute by default.",
            dir.display(),
            clock::format(start as f64),
            clock::format(stop as f64)
        );
    }
    let of = |metric: &str| latest(&connection, metric, "proc", host, start, stop);
    let rss = of("proc_rss_bytes")?;
    // A process's own memory, where it was recorded: its resident size
    // also counts the files it has mapped.
    let private = of("proc_private_bytes")?;
    let threads = of("proc_threads")?;
    let read = of("proc_io_read_bytes_per_sec")?;
    let write = of("proc_io_write_bytes_per_sec")?;
    let seconds = of("proc_cpu_seconds")?;

    struct Row {
        labels: Value,
        cpu: f64,
        rss: f64,
        io: f64,
        id: String,
    }
    let value = |map: &HashMap<String, (Value, f64)>, id: &str| map.get(id).map(|(_, v)| *v);
    let mut rows: Vec<Row> = cpu
        .into_iter()
        .map(|(id, (labels, cpu))| Row {
            cpu,
            rss: value(&private, &id)
                .or_else(|| value(&rss, &id))
                .unwrap_or(0.0),
            io: value(&read, &id).unwrap_or(0.0) + value(&write, &id).unwrap_or(0.0),
            labels,
            id,
        })
        .collect();
    let by = |row: &Row| match args.sort {
        TopSort::Cpu => row.cpu,
        TopSort::Rss => row.rss,
        TopSort::Io => row.io,
    };
    rows.sort_by(|a, b| by(b).total_cmp(&by(a)).then_with(|| a.id.cmp(&b.id)));

    let one = |metric: &str| single(&connection, metric, host, start, stop);
    println!("{}  ({} processes)", clock::format(at), rows.len());
    let mut summary = Vec::new();
    if let (Some(a), Some(b), Some(c)) = (one("sys_load1"), one("sys_load5"), one("sys_load15")) {
        summary.push(format!("load {a:.2} {b:.2} {c:.2}"));
    }
    if let Some(busy) = one("sys_cpu_busy_pct") {
        summary.push(format!("cpu {busy:.1}%"));
    }
    if let (Some(used), Some(total)) = (one("sys_mem_used_bytes"), one("sys_mem_total_bytes")) {
        summary.push(format!(
            "mem {} of {}",
            human_bytes(used as u64),
            human_bytes(total as u64)
        ));
    }
    if !summary.is_empty() {
        println!("{}", summary.join("   "));
    }
    println!();
    println!(
        "{:>8} {:<10} {:>6} {:>9} {:>4} {:>10} {:>10} {:>9}  COMMAND",
        "PID", "USER", "CPU%", "MEM", "THR", "READ/s", "WRITE/s", "TIME"
    );
    for row in rows.iter().take(args.count) {
        let label = |key: &str| printable(row.labels[key].as_str().unwrap_or("-"));
        let rate = |map: &HashMap<String, (Value, f64)>| match value(map, &row.id) {
            Some(bytes) => human_bytes(bytes as u64),
            None => "-".into(),
        };
        println!(
            "{:>8} {:<10.10} {:>6.1} {:>9} {:>4} {:>10} {:>10} {:>9}  {}",
            label("pid"),
            label("user"),
            row.cpu,
            human_bytes(row.rss as u64),
            value(&threads, &row.id).map_or("-".into(), |n| format!("{n:.0}")),
            rate(&read),
            rate(&write),
            value(&seconds, &row.id).map_or("-".into(), human_duration),
            label("comm"),
        );
    }
    Ok(())
}

pub fn exits(args: &ExitsArgs) -> Result<()> {
    let now = epoch_now();
    let since = clock::parse(&args.since, now).context("--since")?;
    let until = clock::parse(&args.until, now).context("--until")?;
    if until < since {
        bail!("--until is before --since");
    }
    let dir = place::to_read(args.data_dir.clone())?;
    let connection = open(&dir, LOGS_DB)?;

    // The indexed keys are hidden columns of the table; each of these is an
    // index lookup.
    let mut sql = format!("SELECT ts, metadata FROM {LOGS_TABLE} WHERE ts BETWEEN ?1 AND ?2");
    let mut values: Vec<Sql> = vec![
        Sql::Integer((since * 1e6) as i64),
        Sql::Integer((until * 1e6) as i64),
    ];
    let comm = args
        .comm
        .as_deref()
        .map(|comm| crate::accounting::as_recorded(comm).to_string());
    let status = args.status.as_deref().map(crate::accounting::as_status);
    for (column, wanted) in [
        ("service", &comm),
        ("status", &status),
        ("host", &args.host),
    ] {
        if let Some(wanted) = wanted {
            values.push(Sql::Text(wanted.clone()));
            sql.push_str(&format!(" AND {column} = ?{}", values.len()));
        }
    }
    // A summary is the same whatever the order; a listing is newest first.
    if !args.summary {
        sql.push_str(" ORDER BY ts DESC");
    }
    // User and unit are read from each record, not indexed: only bound the
    // store's work when every filter is one it can apply itself and this is
    // a listing, not a summary over the whole window.
    let rust_filtered = args.user.is_some() || args.unit.is_some();
    if !args.summary && !rust_filtered {
        values.push(Sql::Integer(args.count as i64));
        sql.push_str(&format!(" LIMIT ?{}", values.len()));
    }

    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;

    #[derive(Default)]
    struct Total {
        count: u64,
        elapsed: f64,
        cpu: f64,
        peak_rss: u64,
        read: u64,
        write: u64,
        failed: u64,
    }
    let mut totals: HashMap<String, Total> = HashMap::new();
    let mut shown = 0;

    if !args.summary {
        println!(
            "{:<19} {:>8} {:<10} {:<9} {:>9} {:>9} {:>9}  COMMAND",
            "ENDED", "PID", "USER", "STATUS", "ELAPSED", "CPU", "PEAK RSS"
        );
    }
    while let Some(row) = rows.next()? {
        let ts: i64 = row.get(0)?;
        let metadata: String = row.get(1)?;
        let record: Value = serde_json::from_str(&metadata)?;
        if record["kind"] != "exit" {
            continue;
        }
        // Not among the indexed keys, so these are read from each record.
        let wanted = |key: &str, value: &Option<String>| {
            value
                .as_deref()
                .is_none_or(|value| record[key].as_str() == Some(value))
        };
        if !wanted("user", &args.user) || !wanted("unit", &args.unit) {
            continue;
        }
        let text = |key: &str| record[key].as_str().unwrap_or("-");
        let shown_text = |key: &str| printable(text(key));
        let number = |key: &str| record[key].as_f64().unwrap_or(0.0);

        if args.summary {
            let key = match args.by {
                SummaryBy::Comm => "service",
                SummaryBy::Unit => "unit",
                SummaryBy::User => "user",
            };
            let total = totals.entry(text(key).to_string()).or_default();
            total.count += 1;
            total.elapsed += number("elapsed_seconds");
            total.cpu += number("cpu_seconds");
            total.peak_rss = total.peak_rss.max(number("peak_rss_bytes") as u64);
            total.read += number("io_read_bytes") as u64;
            total.write += number("io_write_bytes") as u64;
            if crate::accounting::is_failure(text("status")) {
                total.failed += 1;
            }
            continue;
        }
        if shown == args.count {
            break;
        }
        shown += 1;
        let command = match record["cmdline"].as_str() {
            Some(cmdline) if !cmdline.is_empty() => shorten(cmdline, args.width),
            _ => shown_text("service").to_string(),
        };
        println!(
            "{:<19} {:>8} {:<10.10} {:<9} {:>9} {:>9} {:>9}  {}",
            clock::format(ts as f64 / 1e6),
            record["pid"].as_u64().unwrap_or(0),
            shown_text("user"),
            shown_text("status"),
            human_duration(number("elapsed_seconds")),
            human_duration(number("cpu_seconds")),
            human_bytes(number("peak_rss_bytes") as u64),
            command,
        );
    }

    if args.summary {
        let mut totals: Vec<(String, Total)> = totals.into_iter().collect();
        totals.sort_by(|a, b| b.1.cpu.total_cmp(&a.1.cpu).then_with(|| a.0.cmp(&b.0)));
        println!("{} to {}", clock::format(since), clock::format(until));
        println!();
        println!(
            "{:>8} {:>7} {:>10} {:>10} {:>9} {:>10} {:>10}  {}",
            "COUNT",
            "FAILED",
            "CPU",
            "ELAPSED",
            "PEAK RSS",
            "READ",
            "WRITTEN",
            match args.by {
                SummaryBy::Comm => "COMMAND",
                SummaryBy::Unit => "UNIT",
                SummaryBy::User => "USER",
            }
        );
        let all = totals.iter().fold(Total::default(), |mut all, (_, t)| {
            all.count += t.count;
            all.failed += t.failed;
            all.cpu += t.cpu;
            all.elapsed += t.elapsed;
            all.peak_rss = all.peak_rss.max(t.peak_rss);
            all.read += t.read;
            all.write += t.write;
            all
        });
        let print = |name: &str, t: &Total| {
            println!(
                "{:>8} {:>7} {:>10} {:>10} {:>9} {:>10} {:>10}  {}",
                t.count,
                t.failed,
                human_duration(t.cpu),
                human_duration(t.elapsed),
                human_bytes(t.peak_rss),
                human_bytes(t.read),
                human_bytes(t.write),
                printable(name)
            );
        };
        for (name, total) in totals.iter().take(args.count) {
            print(name, total);
        }
        if totals.len() > 1 {
            print(&format!("(all {})", totals.len()), &all);
        }
    } else if shown == 0 {
        println!("(none)");
        eprintln!("timeless-acct: read from {}", dir.display());
    }
    Ok(())
}

/// One process of a job.
pub(crate) struct Node {
    pub id: Vec<u8>,
    pub parent: Option<Vec<u8>>,
    pub name: String,
    pub unit: String,
    pub failed: bool,
    pub ending: String,
    pub start_ns: i64,
    pub duration_ns: i64,
    pub attributes: Value,
}

impl Node {
    /// What it ran, in at most `width` characters; and what it ran before
    /// that, if it was started as something else.
    pub(crate) fn command(&self, width: usize) -> String {
        let text = |key: &str| {
            self.attributes[key]
                .as_str()
                .filter(|text| !text.is_empty())
        };
        let now = shorten(text("process.command_line").unwrap_or(&self.name), width);
        match text("process.started_as") {
            Some(first) => format!("{} → {now}", shorten(first, width)),
            None => now,
        }
    }
}

/// `text` made printable, in at most `width` characters if `width` is
/// not 0.
fn shorten(text: &str, width: usize) -> String {
    let text = printable(text);
    if width == 0 || text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

pub(crate) fn nodes(connection: &Connection, trace: &[u8]) -> Result<Vec<Node>> {
    let mut statement = connection.prepare_cached(&format!(
        "SELECT span_id, parent_span_id, name, status, status_description,
                start_ts, duration_ns, attributes
           FROM {TRACES_TABLE} WHERE trace_id = ?1 ORDER BY start_ts, span_id"
    ))?;
    let rows = statement.query_map([trace], |row| {
        let attributes: Value = serde_json::from_str(&row.get::<_, String>(7)?).unwrap_or_default();
        Ok(Node {
            id: row.get(0)?,
            // The store writes "no parent" as all zeroes.
            parent: row
                .get::<_, Option<Vec<u8>>>(1)?
                .filter(|id| id.iter().any(|byte| *byte != 0)),
            name: row.get(2)?,
            // As the span says of itself, and not taken out of its
            // service's name, which has the host in it.
            unit: attributes["process.unit"]
                .as_str()
                .unwrap_or("-")
                .to_string(),
            failed: row.get::<_, String>(3)? == "error",
            ending: row.get(4)?,
            start_ns: row.get(5)?,
            duration_ns: row.get(6)?,
            attributes,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Draw the processes under `parent`, each on a line, with the lines of
/// the tree to its left.
fn draw(
    all: &[Node],
    children: &HashMap<Option<&[u8]>, Vec<usize>>,
    parent: Option<&[u8]>,
    prefix: &str,
    (left, width): (&mut usize, usize),
    out: &mut Vec<String>,
) {
    let Some(below) = children.get(&parent) else {
        return;
    };
    for (position, index) in below.iter().enumerate() {
        if *left == 0 {
            return;
        }
        *left -= 1;
        let node = &all[*index];
        let last = position + 1 == below.len();
        let (branch, extend) = match (parent.is_none(), last) {
            (true, _) => ("", ""),
            (false, false) => ("├─ ", "│  "),
            (false, true) => ("└─ ", "   "),
        };
        let mut line = format!(
            "{prefix}{branch}{}  {}",
            node.command(width),
            human_duration(node.duration_ns as f64 / 1e9)
        );
        if let Some(cpu) = node.attributes["process.cpu_seconds"].as_f64() {
            line.push_str(&format!(", cpu {}", human_duration(cpu)));
        }
        if let Some(rss) = node.attributes["process.peak_rss_bytes"].as_u64() {
            line.push_str(&format!(", {}", human_bytes(rss)));
        }
        if node.failed {
            line.push_str(&format!("  [{}]", printable(&node.ending)));
        }
        out.push(line);
        draw(
            all,
            children,
            Some(&node.id),
            &format!("{prefix}{extend}"),
            (left, width),
            out,
        );
    }
}

/// The lines of one job's tree.
pub(crate) fn tree(all: &[Node], max: usize, width: usize) -> Vec<String> {
    let known: std::collections::HashSet<&[u8]> = all.iter().map(|n| n.id.as_slice()).collect();
    let mut children: HashMap<Option<&[u8]>, Vec<usize>> = HashMap::new();
    for (index, node) in all.iter().enumerate() {
        // A process whose parent is not among these is a root of the
        // job: its parent is another job's, or its span was not kept.
        let parent = node
            .parent
            .as_deref()
            .filter(|parent| known.contains(parent));
        children.entry(parent).or_default().push(index);
    }
    let mut out = Vec::new();
    let mut left = max;
    draw(all, &children, None, "", (&mut left, width), &mut out);
    if all.len() > max {
        out.push(format!("… and {} more", all.len() - max));
    }
    out
}

/// The latest jobs, at most `args.count`, with at least
/// `args.min_processes` processes started in the window and something in
/// them that was asked for, latest first.
///
/// One query, grouped and cut in the store: the cut comes before the
/// limit, so a busy host's many one-process jobs do not crowd out its
/// few larger ones. What is asked for is had by a process of the job,
/// not by all of them: it is a condition on the group, and the count is
/// of all its processes in the window, as `watch` counts them.
pub(crate) fn latest_jobs(
    connection: &Connection,
    args: &TreesArgs,
    since: f64,
    until: f64,
) -> Result<Vec<Vec<u8>>> {
    let mut values: Vec<Sql> = vec![
        Sql::Integer((since * 1e9) as i64),
        Sql::Integer((until * 1e9) as i64),
    ];
    // A span's service is its host and its unit, `ohm/sshd.service`: a
    // host has no `/` in its name, so the unit is what follows the first.
    // A store copied from another host has that host's name, and a unit
    // asked for alone is on whichever host it is.
    let mut having = Vec::new();
    let comm = args
        .comm
        .as_deref()
        .map(|comm| crate::accounting::as_recorded(comm).to_string());
    let (host_of, unit_of) = (
        "substr(service, 1, instr(service, '/') - 1)",
        "substr(service, instr(service, '/') + 1)",
    );
    let (host, unit) = (args.host.clone(), args.unit.clone());
    let mut wanted: Vec<String> = Vec::new();
    for (column, value) in [("name", comm), (host_of, host), (unit_of, unit)] {
        if let Some(value) = value {
            values.push(Sql::Text(value));
            wanted.push(format!("{column} = ?{}", values.len()));
        }
    }
    // Host and unit are had by one process; the command by any.
    let (by_name, by_place): (Vec<_>, Vec<_>) =
        wanted.into_iter().partition(|w| w.starts_with("name"));
    for each in by_name {
        having.push(format!("MAX({each})"));
    }
    if !by_place.is_empty() {
        having.push(format!("MAX({})", by_place.join(" AND ")));
    }
    if args.failed {
        having.push("MAX(status = 'error')".into());
    }
    values.push(Sql::Integer(args.min_processes as i64));
    having.push(format!("COUNT(*) >= ?{}", values.len()));
    values.push(Sql::Integer(args.count as i64));
    let sql = format!(
        "SELECT trace_id, MAX(start_ts) AS started FROM {TRACES_TABLE}
          WHERE start_ts BETWEEN ?1 AND ?2
          GROUP BY trace_id HAVING {}
          ORDER BY started DESC LIMIT ?{}",
        having.join(" AND "),
        values.len()
    );
    let traces = connection
        .prepare(&sql)?
        .query_map(params_from_iter(values), |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(traces)
}

pub fn trees(args: &TreesArgs) -> Result<()> {
    let now = epoch_now();
    let since = clock::parse(&args.since, now).context("--since")?;
    let until = clock::parse(&args.until, now).context("--until")?;
    if until < since {
        bail!("--until is before --since");
    }
    let dir = place::to_read(args.data_dir.clone())?;
    let connection = open(&dir, TRACES_DB)?;

    let mut jobs: Vec<(Vec<u8>, Vec<Node>)> = latest_jobs(&connection, args, since, until)?
        .into_iter()
        .map(|trace| Ok((trace.clone(), nodes(&connection, &trace)?)))
        .collect::<Result<_>>()?;
    // The jobs most lately at work, shown newest first by when each
    // began, which is the time its header gives: a shell started this
    // morning that ran something a minute ago is among them, and below the
    // jobs begun since.
    jobs.sort_by_key(|(_, all)| std::cmp::Reverse(all.iter().map(|n| n.start_ns).min()));

    if jobs.is_empty() {
        println!("(none)");
        eprintln!("timeless-acct: read from {}", dir.display());
        // Why there are none: nothing stored in the window yet, or only
        // jobs that the filters leave out.
        let stored: i64 = connection.query_row(
            &format!("SELECT count(*) FROM {TRACES_TABLE} WHERE start_ts BETWEEN ?1 AND ?2"),
            params![(since * 1e9) as i64, (until * 1e9) as i64],
            |row| row.get(0),
        )?;
        if stored == 0 {
            println!("Spans become visible when the collector flushes, once a minute by default.");
        } else if args.min_processes > 1 {
            println!(
                "{stored} processes in the window, in no job asked for of {} or more: \
                 --min-processes 1 shows jobs of one process.",
                args.min_processes
            );
        } else {
            println!("{stored} processes in the window, in no job asked for.");
        }
        return Ok(());
    }
    for (trace, all) in jobs.iter().take(args.count) {
        let start = all.iter().map(|n| n.start_ns).min().unwrap_or(0);
        let end = all
            .iter()
            .map(|n| n.start_ns + n.duration_ns)
            .max()
            .unwrap_or(start);
        let cpu: f64 = all
            .iter()
            .filter_map(|n| n.attributes["process.cpu_seconds"].as_f64())
            .sum();
        let failed = all.iter().filter(|n| n.failed).count();
        let mut units: Vec<&str> = all.iter().map(|n| n.unit.as_str()).collect();
        units.sort_unstable();
        units.dedup();
        println!(
            "{}  {} processes over {}, cpu {}{}  in {}  (trace {})",
            clock::format(start as f64 / 1e9),
            all.len(),
            human_duration((end - start) as f64 / 1e9),
            human_duration(cpu),
            if failed > 0 {
                format!(", {failed} failed")
            } else {
                String::new()
            },
            printable(&units.join(", ")),
            hex(trace),
        );
        for line in tree(all, args.max_processes, args.width) {
            println!("  {line}");
        }
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_store_is_read_where_the_reader_may_not_write() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root may write anywhere, and never meets this
        }
        let fixture = crate::testutil::Fixture::new("query_stopped");
        let dir = fixture.path("data");
        std::fs::create_dir_all(&dir).unwrap();
        // A WAL database whose writer has closed, as a stopped collector's
        // is. Plain SQLite: the engine keeps what it opens open for the
        // life of the process, and SQLite shares a log's index among the
        // connections of one process, which would hide what this tests.
        {
            let writer = Connection::open(dir.join(METRICS_DB)).unwrap();
            writer
                .execute_batch(
                    "PRAGMA journal_mode = WAL;
                     CREATE TABLE kept (n INTEGER);
                     INSERT INTO kept VALUES (1), (2);",
                )
                .unwrap();
        }
        assert!(!dir.join(format!("{METRICS_DB}-shm")).exists());
        // The directory and the database are the reader's to read and not
        // to write, as a group member's are.
        let mode = |path: &std::path::Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&dir.join(METRICS_DB), 0o400);
        mode(&dir, 0o500);
        let opened = open(&dir, METRICS_DB).map(|connection| {
            connection
                .query_row("SELECT count(*) FROM kept", [], |row| row.get::<_, i64>(0))
                .unwrap()
        });
        mode(&dir, 0o700);
        assert_eq!(opened.unwrap(), 2);
    }

    #[test]
    fn many_jobs_of_one_process_do_not_crowd_out_the_larger_ones() {
        use crate::model::{MetricBatch, Span};
        use crate::sink::embedded::{EmbeddedOptions, EmbeddedSink};
        use crate::sink::{Sink, Tick};

        const T0: i64 = 1_753_000_000;
        // A job is a trace; `members` its processes, as (command, ok).
        let job = |trace: u16, at: i64, unit: &str, members: &[(&str, bool)]| -> Vec<Span> {
            let mut id = [0u8; 16];
            id[14..].copy_from_slice(&trace.to_be_bytes());
            members
                .iter()
                .enumerate()
                .map(|(n, (name, ok))| Span {
                    trace_id: id,
                    span_id: [n as u8 + 1; 8],
                    parent_span_id: (n > 0).then_some([1; 8]),
                    name: (*name).into(),
                    unit: unit.into(),
                    ok: Some(*ok),
                    ending: if *ok {
                        String::new()
                    } else {
                        "exited 1".into()
                    },
                    start_ns: (T0 + at) * 1_000_000_000 + n as i64,
                    duration_ns: 1_000_000,
                    attributes: serde_json::Map::new(),
                })
                .collect()
        };
        let fixture = crate::testutil::Fixture::new("query_latest_jobs");
        let dir = fixture.path("data");
        let mut sink = EmbeddedSink::open(&EmbeddedOptions {
            dir: dir.clone(),
            ..EmbeddedOptions::default()
        })
        .unwrap();
        // Three jobs of several processes, then two hundred of one: a
        // healthcheck's, every second, as a database in a container makes.
        let mut spans = Vec::new();
        spans.extend(job(
            1,
            10,
            "build.service",
            &[("make", true), ("cc", true), ("cc", true)],
        ));
        spans.extend(job(2, 20, "ci.service", &[("sh", true), ("git", false)]));
        spans.extend(job(3, 30, "build.service", &[("make", true), ("ld", true)]));
        for n in 0..200 {
            spans.extend(job(
                100 + n,
                100 + i64::from(n),
                "db.service",
                &[("postgres", true)],
            ));
        }
        sink.write(
            "h",
            &Tick {
                metrics: &MetricBatch::new(T0),
                events: &[],
                spans: &spans,
            },
        )
        .unwrap();
        sink.flush().unwrap();

        let connection = open(&dir, TRACES_DB).unwrap();
        let latest = |args: TreesArgs| -> Vec<u16> {
            latest_jobs(&connection, &args, T0 as f64, (T0 + 3600) as f64)
                .unwrap()
                .iter()
                .map(|trace| u16::from_be_bytes([trace[14], trace[15]]))
                .collect()
        };
        let args = || TreesArgs {
            data_dir: None,
            since: String::new(),
            until: String::new(),
            comm: None,
            unit: None,
            host: Some("h".into()),
            failed: false,
            min_processes: 2,
            count: 5,
            max_processes: 60,
            width: 72,
        };
        assert_eq!(latest(args()), [3, 2, 1]);
        assert_eq!(latest(TreesArgs { count: 2, ..args() }), [3, 2]);
        assert_eq!(
            latest(TreesArgs {
                min_processes: 3,
                ..args()
            }),
            [1]
        );
        assert_eq!(
            latest(TreesArgs {
                min_processes: 1,
                count: 3,
                ..args()
            }),
            [299, 298, 297]
        );
        // What is asked for is had by one process of the job, and the job
        // is counted whole: `git` is one of two.
        assert_eq!(
            latest(TreesArgs {
                comm: Some("git".into()),
                ..args()
            }),
            [2]
        );
        assert_eq!(
            latest(TreesArgs {
                failed: true,
                ..args()
            }),
            [2]
        );
        assert_eq!(
            latest(TreesArgs {
                unit: Some("build.service".into()),
                ..args()
            }),
            [3, 1]
        );
        assert_eq!(
            latest(TreesArgs {
                comm: Some("cc".into()),
                ..args()
            }),
            [1]
        );
    }

    fn node(id: u8, parent: Option<u8>, command: &str, failed: bool) -> Node {
        Node {
            id: vec![id; 8],
            parent: parent.map(|id| vec![id; 8]),
            name: command.split(' ').next().unwrap().into(),
            unit: "build.service".into(),
            failed,
            ending: "exited 1".into(),
            start_ns: i64::from(id),
            duration_ns: 1_500_000_000,
            attributes: serde_json::json!({
                "process.command_line": command,
                "process.cpu_seconds": 1.25,
                "process.peak_rss_bytes": 10_485_760,
            }),
        }
    }

    #[test]
    fn a_job_is_drawn_with_what_a_terminal_acts_on_written_out() {
        let all = [
            node(1, None, "sh -c \x1b[2J\x1b[H", false),
            node(2, Some(1), "printf \x1b]52;c;aGk=\x07", true),
        ];
        let lines = tree(&all, 60, 72);
        assert!(lines[0].starts_with("sh -c \\x1b[2J\\x1b[H  "), "{lines:?}");
        assert!(
            lines[1].starts_with("└─ printf \\x1b]52;c;aGk=\\x07  "),
            "{lines:?}"
        );
        // Shortened after it is written out, so that the width holds.
        let narrow = tree(&all[..1], 60, 10);
        assert_eq!(narrow[0].split("  ").next().unwrap(), "sh -c \\x1…");
    }

    #[test]
    fn a_job_is_drawn_as_the_tree_it_was() {
        let all = [
            node(1, None, "make all", false),
            node(2, Some(1), "cc -c a.c", false),
            node(3, Some(2), "as a.s", false),
            node(4, Some(1), "cc -c b.c", true),
            node(5, Some(1), "ld a.o b.o", false),
        ];
        let figures = "1.5s, cpu 1.2s, 10.0 MiB";
        assert_eq!(
            tree(&all, 60, 72),
            [
                format!("make all  {figures}"),
                format!("├─ cc -c a.c  {figures}"),
                format!("│  └─ as a.s  {figures}"),
                format!("├─ cc -c b.c  {figures}  [exited 1]"),
                format!("└─ ld a.o b.o  {figures}"),
            ]
        );
    }

    #[test]
    fn a_pipeline_has_a_root_for_each_command() {
        // Each is the child of a shell that is not part of the job.
        let all = [
            node(1, Some(99), "cat log", false),
            node(2, Some(99), "grep error", false),
        ];
        let lines = tree(&all, 60, 72);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("cat log  "));
        assert!(lines[1].starts_with("grep error  "));
    }

    #[test]
    fn a_long_job_is_cut_short_and_says_so() {
        let mut all = vec![node(1, None, "make", false)];
        all.extend((2..=100).map(|id| node(id, Some(1), "cc", false)));
        let lines = tree(&all, 10, 72);
        assert_eq!(lines.len(), 11);
        assert_eq!(lines[10], "… and 90 more");
    }

    #[test]
    fn a_command_is_shown_with_what_it_was_started_as_and_no_wider_than_asked() {
        let mut shell = node(1, None, "/bin/false", true);
        shell.attributes["process.started_as"] = "sh -c sleep 11; /bin/false".into();
        assert_eq!(shell.command(72), "sh -c sleep 11; /bin/false → /bin/false");
        assert_eq!(shell.command(10), "sh -c sle… → /bin/false");

        let linker = node(2, None, &format!("ld {}", "-L/usr/lib ".repeat(40)), false);
        assert_eq!(linker.command(20).chars().count(), 20);
        assert!(linker.command(20).ends_with('…'));
        assert_eq!(linker.command(0).chars().count(), 3 + 11 * 40);

        // With no command line, its name is what there is.
        let mut bare = node(3, None, "kworker", false);
        bare.attributes = serde_json::json!({});
        assert_eq!(bare.command(72), "kworker");
    }
}
