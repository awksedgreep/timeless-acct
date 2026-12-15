//! Own three SQLite databases through the in-process engine.
//!
//! The layout is the one the Timeless signal servers use: one database per
//! signal, the tables named `metric_samples`, `logs`, and `traces`, each
//! guarded by the same owner lease. A directory written here can be handed
//! to the three signal servers as it stands. The lease is what stops a
//! server and a collector from owning it at once.

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use crate::encode::{event_metadata, prometheus_text, resource, scope};

use super::{Footprint, Sink, Tick};
use crate::accounting::{human_bytes, human_duration};
use crate::clock;
use crate::model::{Event, Span};
use std::ops::DerefMut;

pub const METRICS_DB: &str = "metrics.db";
pub const LOGS_DB: &str = "logs.db";
pub const TRACES_DB: &str = "traces.db";
pub const METRICS_TABLE: &str = "metric_samples";
pub const LOGS_TABLE: &str = "logs";
pub const TRACES_TABLE: &str = "traces";

/// The keys the logs plane indexes by default, in its order.
const LOG_INDEX_KEYS: &str = "service,path,status,host";
/// Source entries one optimize pass may rewrite.
const OPTIMIZE_BUDGET: u32 = 65_536;
/// Free pages one maintenance pass may return: a bound on the time it holds
/// the database, at 4 KiB a page.
const VACUUM_PAGES: u32 = 16_384;
/// What a write-ahead log may keep of the size it once grew to. A
/// maintenance pass writes tens of megabytes; a tick writes a few pages.
const WAL_KEPT: u32 = 8 << 20;
/// The owner lease the signal servers take, relative to the database.
const LEASE_SUFFIX: &str = ".timeless-api.lock";

#[derive(Debug, Clone)]
pub struct EmbeddedOptions {
    pub dir: PathBuf,
    /// How long raw samples are kept, as the engine spells it: `7d`.
    pub retention: String,
    /// The rollup ladder: `5m@30d,1h@180d`. Empty for none.
    pub rollups: String,
    /// How long accounting records are kept.
    pub log_retention: String,
    /// How long spans are kept.
    pub trace_retention: String,
    /// What the store may take on disk, in bytes. Over it, the oldest of
    /// the least valuable kind is pruned until it fits.
    pub limit: Option<u64>,
}

impl Default for EmbeddedOptions {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("timeless-acct-data"),
            retention: "7d".into(),
            rollups: "5m@30d,1h@180d".into(),
            log_retention: "30d".into(),
            trace_retention: "30d".into(),
            limit: Some(2 << 30),
        }
    }
}

/// Table arguments go into SQL text, where a quote would end the literal.
fn table_argument(name: &str, value: &str) -> Result<String> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | ',' | '_'))
    {
        bail!("{name} {value:?} is not a duration or a rollup ladder");
    }
    Ok(format!("{name}='{value}'"))
}

/// How private a store's files are: as private as its directory. Its
/// owner's always; its group's to read when the directory lets the group
/// in, as a service's does for the users who watch it; never anyone else's.
fn privacy(dir: &Path) -> Result<u32> {
    let mode = fs::metadata(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .permissions()
        .mode();
    Ok(0o600 | (mode & 0o040))
}

/// Give a file the store's privacy, whatever the umask said when it was made.
fn keep(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

/// An exclusive advisory lock, held for as long as the file is open.
fn lease(database: &Path, mode: u32) -> Result<File> {
    let mut name = database.as_os_str().to_owned();
    name.push(LEASE_SUFFIX);
    let path = PathBuf::from(name);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open owner lease {}", path.display()))?;
    keep(&path, mode);
    // SAFETY: flock takes a descriptor this function owns.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        bail!(
            "{} is owned by another process (a signal server, or another collector)",
            database.display()
        );
    }
    Ok(file)
}

/// Whether a collector or a server holds this database now. A reader asks
/// with a shared lock, which a read-only descriptor may take and which
/// fails only while the owner's exclusive one is held.
pub fn is_owned(database: &Path) -> bool {
    let mut name = database.as_os_str().to_owned();
    name.push(LEASE_SUFFIX);
    let Ok(file) = File::open(PathBuf::from(name)) else {
        // No lease file: nothing has ever owned it, or it was copied.
        return false;
    };
    // SAFETY: flock takes a descriptor this function owns; dropping the
    // file releases the lock.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    rc != 0
}

/// Open one database the way the signal servers do, and make the engine's
/// tables available on the connection.
pub fn open(path: &Path, mode: u32) -> Result<Connection> {
    let connection = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    keep(path, mode);
    // auto_vacuum comes first: it can only be chosen while the database is
    // empty, and switching to WAL writes the header that ends that. The
    // page size is the traces server's, for the same reason and at the
    // same moment; a database that has pages already keeps its own.
    if path.file_name().is_some_and(|name| name == TRACES_DB) {
        connection.execute_batch("PRAGMA page_size = 16384;")?;
    }
    connection.execute_batch(&format!(
        "PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA wal_autocheckpoint = 1000;
         PRAGMA journal_size_limit = {WAL_KEPT};
         PRAGMA temp_store = MEMORY;
         PRAGMA busy_timeout = 5000;"
    ))?;
    // SQLite makes the log and its index as private as the database, but
    // a store whose directory has changed keeps the ones it had.
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        keep(Path::new(&name), mode);
    }
    timeless_ext::register_telemetry(&connection)
        .map_err(|error| anyhow!("register the timeless engine: {error}"))?;

    let capabilities: String =
        connection.query_row("SELECT timeless_capabilities()", [], |row| row.get(0))?;
    let capabilities: serde_json::Value = serde_json::from_str(&capabilities)?;
    if capabilities["data_abi"] != 1 {
        bail!(
            "the timeless engine speaks data ABI {}, and this collector speaks 1",
            capabilities["data_abi"]
        );
    }
    Ok(connection)
}

/// Give the kernel back what was used and freed.
///
/// Compaction decodes and rewrites much of a store at once, and a burst
/// of processes ending is held until it is flushed: either is a heap
/// several times the size the collector otherwise runs in. glibc keeps
/// what is freed for the next allocation of that size, which may be an
/// hour away, or never come.
/// Bytes an unprivileged writer may still take on the filesystem `dir` is
/// on, if that can be asked.
fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: a NUL-terminated path, and room for the answer.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs succeeded, and filled it.
    let stat = unsafe { stat.assume_init() };
    // Their widths are the platform's: 64 bits here, not everywhere.
    #[allow(clippy::useless_conversion)]
    Some(u64::from(stat.f_bavail) * u64::from(stat.f_frsize))
}

pub(crate) fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim takes no pointer and leaves every allocation
    // as it was.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The store's three databases, and what writing and maintaining them
/// needs. A maintenance pass in the background takes it to a thread of
/// its own, and gives it back when it is done.
pub struct Store {
    metrics: Connection,
    logs: Connection,
    traces: Connection,
    /// Whether a transaction is open on `metrics`, holding the samples
    /// written since the last flush. The engine stores a transaction's
    /// samples when it commits, a chunk a series: committing at each
    /// flush, not at each tick, keeps that to one chunk a series a flush
    /// where a commit a tick made one a tick.
    gathering: bool,
    /// For each database, in `Kind::FILES` order, whether its last
    /// checkpoint was kept from cutting its log back by a reader: that
    /// log is not what pruning can make smaller, and is left out of what
    /// is fitted to the limit until a checkpoint gets through.
    wal_held: std::cell::Cell<[bool; 3]>,
    dir: PathBuf,
    limit: Option<u64>,
    /// Seconds of samples kept while anything else can give way: what
    /// rewinding reads.
    samples_floor: i64,
}

/// What a maintenance pass gives back: the store, how it went, and what
/// each of its steps took.
type Pass = (Store, Result<()>, Vec<(&'static str, f64)>);

pub struct EmbeddedSink {
    /// Absent while a maintenance pass in the background has it.
    store: Option<Store>,
    /// Whether maintenance is done on a thread of its own, while ticks
    /// go on being taken; else in the caller's.
    background: bool,
    running: Option<std::thread::JoinHandle<Pass>>,
    /// How the last pass in the background went, until it is asked.
    ended: Option<Result<()>>,
    /// What was written while the store was away, to be stored when it
    /// is back.
    held: Held,
    /// What the store took when it was lent.
    lent_footprint: Option<Footprint>,
    dir: PathBuf,
    /// Bytes of the samples' bodies encoded so far. Records and spans are
    /// stored as rows, and not encoded.
    encoded_samples: u64,
    /// How long each step of the last maintenance pass took.
    steps: Vec<(&'static str, f64)>,
    /// What a pass in the background waits on before it starts, in a
    /// test that writes while the store is away.
    #[cfg(test)]
    gate: Option<std::sync::mpsc::Receiver<()>>,
    _leases: [File; 3],
}

/// Ticks written while a maintenance pass has the store: a minute's worth
/// is a few hundred kilobytes of samples, and the records of what ended.
#[derive(Default)]
struct Held {
    host: String,
    bodies: Vec<String>,
    events: Vec<Event>,
    spans: Vec<Span>,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.bodies.is_empty() && self.events.is_empty() && self.spans.is_empty()
    }
}

impl std::ops::Deref for EmbeddedSink {
    type Target = Store;

    fn deref(&self) -> &Store {
        self.store
            .as_ref()
            .expect("the store is with a maintenance pass")
    }
}

impl std::ops::DerefMut for EmbeddedSink {
    fn deref_mut(&mut self) -> &mut Store {
        self.store
            .as_mut()
            .expect("the store is with a maintenance pass")
    }
}

/// What is in the store, in the order it is given up when the store is
/// over its limit: the least valuable first. Samples are most of the
/// bytes and nobody looks at a process's series from three weeks ago;
/// spans are interesting for as long as their exits are; rollups go
/// finest first, since the coarsest is the long view; records are the
/// audit trail, at forty bytes each, and go last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Samples,
    Spans,
    /// Samples rolled up to this many seconds.
    Rollups(i64),
    Records,
}

impl Kind {
    /// The three the store always has, one to a file.
    const FILES: [Kind; 3] = [Kind::Samples, Kind::Spans, Kind::Records];

    fn name(self) -> String {
        match self {
            Kind::Samples => "samples".into(),
            Kind::Spans => "spans".into(),
            Kind::Rollups(resolution) => {
                format!("{} rollups", human_duration(resolution as f64))
            }
            Kind::Records => "records".into(),
        }
    }

    /// Timestamps as the store keeps them: seconds, nanoseconds, and
    /// microseconds to the second.
    fn per_second(self) -> i64 {
        match self {
            Kind::Samples | Kind::Rollups(_) => 1,
            Kind::Spans => 1_000_000_000,
            Kind::Records => 1_000_000,
        }
    }
}

/// The errors of steps that are each taken whatever became of the others:
/// the first is what is said, and how many more there were.
#[derive(Default)]
struct Failures(Vec<anyhow::Error>);

impl Failures {
    fn note<T>(&mut self, result: Result<T>) {
        if let Err(error) = result {
            self.0.push(error);
        }
    }

    fn into_result(self) -> Result<()> {
        let mut errors = self.0.into_iter();
        match errors.next() {
            None => Ok(()),
            Some(first) => match errors.len() {
                0 => Err(first),
                more => Err(first.context(format!("and {more} more step(s) failed"))),
            },
        }
    }
}

/// What the store gave up to fit its limit: a kind, and the moment
/// before which it is gone, in epoch seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pruned {
    pub kind: Kind,
    pub before: f64,
}

/// The last hour of anything is never pruned: a limit under an hour of
/// data is a misconfiguration, not a policy.
const KEPT_WHATEVER: i64 = 3600;

/// A day of samples is kept while spans, rollups, and records can give
/// way: the samples are what a moment is rewound to, and a store that
/// can be rewound only an hour has lost what it is for.
const SAMPLES_KEPT: i64 = 86_400;

/// Bytes the filesystem the store is on keeps free: below this the store
/// is over its limit, whatever the limit, so that it gives up its oldest
/// rather than fail to write its newest.
const FREE_KEPT: u64 = 128 << 20;

impl EmbeddedSink {
    pub fn open(options: &EmbeddedOptions) -> Result<Self> {
        // A store holds what every process on the host was run with. A new
        // one is its owner's to read, and no one else's; a directory made
        // for it, as a service's is, says who else may.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&options.dir)
            .with_context(|| format!("create {}", options.dir.display()))?;
        let mode = privacy(&options.dir)?;
        let metrics_path = options.dir.join(METRICS_DB);
        let logs_path = options.dir.join(LOGS_DB);
        let traces_path = options.dir.join(TRACES_DB);
        let leases = [
            lease(&metrics_path, mode)?,
            lease(&logs_path, mode)?,
            lease(&traces_path, mode)?,
        ];

        let metrics = open(&metrics_path, mode)?;
        let mut arguments = vec![table_argument("retention", &options.retention)?];
        if !options.rollups.is_empty() {
            arguments.push(table_argument("rollups", &options.rollups)?);
        }
        // The arguments of an existing table are the ones it was created
        // with; these apply to a new one.
        metrics.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {METRICS_TABLE}
             USING timeless_metrics({});",
            arguments.join(", ")
        ))?;

        let logs = open(&logs_path, mode)?;
        logs.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {LOGS_TABLE}
             USING timeless_logs(index_keys='{LOG_INDEX_KEYS}', timestamp_unit='us', {});",
            table_argument("retention", &options.log_retention)?
        ))?;

        let traces = open(&traces_path, mode)?;
        traces.execute_batch(&format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {TRACES_TABLE}
             USING timeless_traces({});",
            table_argument("retention", &options.trace_retention)?
        ))?;

        // A table an older engine made may need its shadow tables brought
        // to this engine's layout before it opens, and a reader cannot do
        // it: the collector, the writer, does it at its start. On a table
        // already current it changes nothing.
        for (connection, table) in [
            (&metrics, METRICS_TABLE),
            (&logs, LOGS_TABLE),
            (&traces, TRACES_TABLE),
        ] {
            connection
                .query_row("SELECT timeless_upgrade(?1)", [table], |row| {
                    row.get::<_, String>(0)
                })
                .with_context(|| format!("upgrade {table} to this engine's layout"))?;
        }

        // The collector compacts on its own schedule (`maintain`); the
        // table need not take a step of its own at every commit, and the
        // logs and traces need not compact a second time, inline, in the
        // write of a flush.
        Store::command(&metrics, METRICS_TABLE, "flush_interval:off")?;
        Store::command(&logs, LOGS_TABLE, "auto_optimize:off")?;
        Store::command(&traces, TRACES_TABLE, "auto_optimize:off")?;

        Ok(Self {
            store: Some(Store {
                metrics,
                logs,
                traces,
                gathering: false,
                wal_held: std::cell::Cell::new([false; 3]),
                dir: options.dir.clone(),
                limit: options.limit,
                samples_floor: SAMPLES_KEPT,
            }),
            background: false,
            running: None,
            ended: None,
            held: Held::default(),
            lent_footprint: None,
            dir: options.dir.clone(),
            encoded_samples: 0,
            steps: Vec::new(),
            #[cfg(test)]
            gate: None,
            _leases: leases,
        })
    }

    /// Maintain the store on a thread of its own, holding what is written
    /// meanwhile, so that no tick waits on a pass.
    pub fn in_background(mut self) -> Self {
        self.background = true;
        self
    }
}

impl Store {
    fn connection(&self, kind: Kind) -> (&Connection, &str, &str) {
        match kind {
            Kind::Samples | Kind::Rollups(_) => (&self.metrics, METRICS_TABLE, METRICS_DB),
            Kind::Spans => (&self.traces, TRACES_TABLE, TRACES_DB),
            Kind::Records => (&self.logs, LOGS_TABLE, LOGS_DB),
        }
    }

    /// The rollup ladder the store keeps, as the engine persists it:
    /// `(resolution, retention)` in seconds, finest first; a retention of
    /// zero is forever.
    fn ladder(&self) -> Result<Vec<(i64, i64)>> {
        let spec: Option<String> = self
            .metrics
            .query_row(
                &format!("SELECT CAST(v AS TEXT) FROM {METRICS_TABLE}_meta WHERE k = 'rollups'"),
                [],
                |row| row.get(0),
            )
            .optional()?;
        let mut tiers = Vec::new();
        for part in spec.unwrap_or_default().split(',') {
            if let Some((resolution, retention)) = part.trim().split_once(':') {
                if let (Ok(resolution), Ok(retention)) =
                    (resolution.parse::<i64>(), retention.parse::<i64>())
                {
                    tiers.push((resolution, retention));
                }
            }
        }
        tiers.sort_unstable();
        Ok(tiers)
    }

    /// What the store holds, in the order it is given up, each with the
    /// seconds of it that are kept at that step: samples down to a day
    /// first, then spans, rollups finest first, and records, each down to
    /// its last hour; then samples again, down to what the rollups have
    /// not yet been made from. A sample is only given up once every tier
    /// holds it: the engine makes a bucket from what raw samples there
    /// are when the bucket is done, and makes it once.
    fn by_value(&self) -> Result<Vec<(Kind, i64)>> {
        let ladder = self.ladder()?;
        // A tier makes a bucket a bucket after it ends, so the samples of
        // the two newest buckets of the coarsest are not yet all in it.
        let unrolled = ladder
            .iter()
            .map(|(resolution, _)| 2 * resolution)
            .max()
            .unwrap_or(0)
            .max(KEPT_WHATEVER);
        let mut kinds = vec![
            (Kind::Samples, self.samples_floor.max(unrolled)),
            (Kind::Spans, KEPT_WHATEVER),
        ];
        kinds.extend(
            ladder
                .into_iter()
                .map(|(r, _)| (Kind::Rollups(r), KEPT_WHATEVER)),
        );
        kinds.push((Kind::Records, KEPT_WHATEVER));
        kinds.push((Kind::Samples, unrolled));
        Ok(kinds)
    }

    /// The limit to fit, in bytes: the one given, or less where the
    /// filesystem has less than `FREE_KEPT` left beside the store.
    fn target(&self, limit: Option<u64>) -> Result<Option<u64>> {
        let free = free_bytes(&self.dir);
        let tight = match free {
            Some(free) if free < FREE_KEPT => Some(self.bytes()?.saturating_sub(FREE_KEPT - free)),
            _ => None,
        };
        Ok(match (limit, tight) {
            (Some(limit), Some(tight)) => Some(limit.min(tight)),
            (limit, tight) => limit.or(tight),
        })
    }

    /// Give up what is older than `cutoff`, in epoch seconds, of a kind.
    /// Samples, spans, and records are pruned outright. A rollup tier is
    /// given a shorter window, which the engine applies at the compaction
    /// that follows; the store's ladder stays shortened.
    fn prune(&self, kind: Kind, cutoff: i64) -> Result<()> {
        let (connection, table, _) = self.connection(kind);
        match kind {
            Kind::Rollups(resolution) => {
                let Some((_, newest)) = self.range(Kind::Samples)? else {
                    return Ok(());
                };
                let ladder = self
                    .ladder()?
                    .into_iter()
                    .map(|(r, kept)| {
                        let kept = if r == resolution {
                            (newest - cutoff).max(KEPT_WHATEVER)
                        } else {
                            kept
                        };
                        if kept == 0 {
                            format!("{r}s@forever")
                        } else {
                            format!("{r}s@{kept}s")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                Self::command(connection, table, &format!("rollups:{ladder}"))?;
                Self::command(connection, table, "compact")?;
            }
            _ => Self::command(
                connection,
                table,
                &format!("prune:{}", cutoff * kind.per_second()),
            )?,
        }
        self.vacuum(connection)?;
        self.checkpoint(connection)?;
        Ok(())
    }

    /// What the store takes on disk: the pages in use of each database,
    /// and its write-ahead log. Free pages are not counted; they are
    /// given back at the next vacuum, and a store that has just pruned is
    /// as small as it is about to be.
    pub fn bytes(&self) -> Result<u64> {
        self.measure(false)
    }

    /// What the store takes, less the logs a reader is holding: what
    /// pruning can make smaller, and so what is fitted to the limit.
    fn bytes_to_fit(&self) -> Result<u64> {
        self.measure(true)
    }

    fn measure(&self, leave_held: bool) -> Result<u64> {
        let held = self.wal_held.get();
        let mut total = 0;
        for (slot, kind) in Kind::FILES.into_iter().enumerate() {
            let (connection, _, file) = self.connection(kind);
            let page = |what: &str| -> Result<i64> {
                Ok(connection.query_row(&format!("PRAGMA {what}"), [], |row| row.get(0))?)
            };
            let used = page("page_count")? - page("freelist_count")?;
            total += (used.max(0) * page("page_size")?) as u64;
            if leave_held && held[slot] {
                continue;
            }
            let mut log = self.dir.join(file).into_os_string();
            log.push("-wal");
            total += fs::metadata(log).map(|m| m.len()).unwrap_or(0);
        }
        Ok(total)
    }

    /// Cut a database's write-ahead log back, and note whether a reader
    /// kept it from being.
    fn checkpoint(&self, connection: &Connection) -> Result<()> {
        let busy: i64 =
            connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        let slot = Kind::FILES
            .iter()
            .position(|kind| std::ptr::eq(self.connection(*kind).0, connection));
        if let Some(slot) = slot {
            let mut held = self.wal_held.get();
            held[slot] = busy != 0;
            self.wal_held.set(held);
        }
        Ok(())
    }

    /// The first and last moments the store holds of a kind, in epoch
    /// seconds, from what it keeps of each chunk: no payload is read.
    fn range(&self, kind: Kind) -> Result<Option<(i64, i64)>> {
        let (connection, table, _) = self.connection(kind);
        let sql = match kind {
            Kind::Samples => {
                format!("SELECT min(ts_min), max(ts_max) FROM {table}_chunks WHERE resolution = 0")
            }
            Kind::Rollups(resolution) => format!(
                "SELECT min(ts_min), max(ts_max) FROM {table}_chunks WHERE resolution = {resolution}"
            ),
            Kind::Spans | Kind::Records => {
                format!("SELECT min(ts_min), max(ts_max) FROM {table}_blocks")
            }
        };
        let bounds: (Option<i64>, Option<i64>) =
            connection.query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let per = kind.per_second();
        Ok(match bounds {
            (Some(first), Some(last)) => Some((first / per, last / per)),
            _ => None,
        })
    }

    /// Give back every page the store has freed.
    fn vacuum(&self, connection: &Connection) -> Result<()> {
        loop {
            // The pragma answers with a row for each page it frees, and
            // frees a page for each row that is asked for. Run as a
            // statement that answers nothing, it frees one.
            let mut vacuum =
                connection.prepare(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES})"))?;
            let mut freed = vacuum.query([])?;
            let mut rows = 0;
            while freed.next()?.is_some() {
                rows += 1;
            }
            if rows < VACUUM_PAGES {
                return Ok(());
            }
        }
    }

    /// Prune the oldest of the least valuable kind until the store is
    /// under its limit, or until every kind is down to its last hour.
    /// Returns what was pruned, in order, and whether the limit was met.
    pub fn fit(&mut self) -> Result<(Vec<Pruned>, bool)> {
        let Some(limit) = self.target(self.limit)? else {
            return Ok((Vec::new(), true));
        };
        self.settle()?;
        let mut pruned = Vec::new();
        for (kind, kept) in self.by_value()? {
            // A tenth of what is held at a time, so that it fits in a few
            // rounds and lands near the limit. Pruning is chunk-granular:
            // a chunk that reaches past the cutoff stays whole, so a round
            // that frees nothing doubles the step rather than giving up.
            let mut step: Option<i64> = None;
            loop {
                if self.bytes_to_fit()? <= limit {
                    return Ok((pruned, true));
                }
                let Some((first, last)) = self.range(kind)? else {
                    break;
                };
                let held = last - first;
                let this = step.unwrap_or((held / 10).max(60));
                if held <= kept || this >= held {
                    break;
                }
                // Never into what is kept of it.
                let cutoff = (first + this).min(last - kept);
                let before = self.bytes_to_fit()?;
                self.prune(kind, cutoff)?;
                // A rollup tier is judged by its reach alone: the pass that
                // applies its window merges chunks too, and that frees
                // bytes without giving anything up.
                let moved = self.range(kind)? != Some((first, last));
                let freed = !matches!(kind, Kind::Rollups(_)) && self.bytes_to_fit()? < before;
                if !moved && !freed {
                    if cutoff >= last - kept {
                        break;
                    }
                    step = Some(this * 2);
                    continue;
                }
                step = None;
                match pruned.last_mut() {
                    // One line per kind, saying how far back it reached.
                    Some(Pruned { kind: same, before }) if *same == kind => {
                        *before = cutoff as f64;
                    }
                    _ => pruned.push(Pruned {
                        kind,
                        before: cutoff as f64,
                    }),
                }
            }
        }
        Ok((pruned, self.bytes_to_fit()? <= limit))
    }

    /// Commit the samples gathered since the last flush. A commit that
    /// fails is rolled back, so that the next tick starts a transaction
    /// of its own and not inside one that cannot end.
    fn settle(&mut self) -> Result<()> {
        if !self.gathering {
            return Ok(());
        }
        self.gathering = false;
        if self.metrics.is_autocommit() {
            // SQLite rolled it back itself, on a full disk or an I/O
            // error, and what it gathered went with it.
            bail!("store samples: what was gathered since the last flush was rolled back");
        }
        if let Err(error) = self.metrics.execute_batch("COMMIT") {
            let _ = self.metrics.execute_batch("ROLLBACK");
            return Err(error).context("store samples");
        }
        Ok(())
    }

    /// Give the pages compaction and pruning freed back to the
    /// filesystem, and cut each write-ahead log back.
    fn give_back(&self) -> Result<()> {
        let mut failed = Failures::default();
        for connection in [&self.metrics, &self.logs, &self.traces] {
            failed.note(self.vacuum(connection));
            // All of that went through the write-ahead log, which keeps
            // the size it grew to until it is cut back. A reader in the
            // way leaves it for the next pass.
            failed.note(self.checkpoint(connection));
        }
        failed.into_result()
    }

    /// One line for each kind the store gave up some of to fit, saying how
    /// far back it now reaches; and one if it still does not fit.
    fn say_pruned(&self, pruned: &[Pruned], fits: bool) {
        let limit = self
            .limit
            .map_or_else(|| "what the disk has".into(), human_bytes);
        for Pruned { kind, before } in pruned {
            eprintln!(
                "timeless-acct: the store is over {limit}: {} before {} are gone",
                kind.name(),
                clock::format(*before)
            );
        }
        if !fits {
            eprintln!(
                "timeless-acct: the store is {} with the least it keeps of everything, over {limit}",
                self.bytes().map_or_else(|_| "?".into(), human_bytes),
            );
        }
    }

    fn command(connection: &Connection, table: &str, command: &str) -> Result<()> {
        connection
            .execute(
                &format!("INSERT INTO {table}({table}) VALUES (?1)"),
                params![command],
            )
            .with_context(|| format!("{table}: {command}"))?;
        Ok(())
    }
}

impl Store {
    /// Store ticks: their samples' bodies, gathered until the next flush,
    /// and their records and spans.
    fn write(
        &mut self,
        host: &str,
        bodies: &[String],
        events: &[Event],
        spans: &[Span],
    ) -> Result<()> {
        if !bodies.is_empty() {
            // A transaction SQLite rolled back itself is no longer there
            // to gather in.
            if !self.gathering || self.metrics.is_autocommit() {
                self.metrics
                    .execute_batch("BEGIN IMMEDIATE")
                    .context("begin gathering samples")?;
                self.gathering = true;
            }
            for body in bodies {
                // Bound as a BLOB: the engine reads TEXT in this column as
                // a command and a BLOB as a body to ingest.
                self.metrics
                    .execute(
                        &format!("INSERT INTO {METRICS_TABLE}({METRICS_TABLE}) VALUES (?1)"),
                        params![body.as_bytes()],
                    )
                    .context("store samples")?;
            }
        }
        if !events.is_empty() {
            let transaction = self.logs.transaction()?;
            {
                let mut insert = transaction.prepare_cached(&format!(
                    "INSERT INTO {LOGS_TABLE}(ts, level, message, metadata)
                     VALUES (?1, ?2, ?3, ?4)"
                ))?;
                for event in events {
                    let metadata = serde_json::Value::Object(event_metadata(host, event));
                    insert.execute(params![
                        event.ts_us,
                        event.level.as_str(),
                        event.message,
                        metadata.to_string()
                    ])?;
                }
            }
            transaction.commit().context("store accounting records")?;
        }
        if !spans.is_empty() {
            let scope = scope().to_string();
            let transaction = self.traces.transaction()?;
            {
                let mut insert = transaction.prepare_cached(&format!(
                    "INSERT INTO {TRACES_TABLE}(
                       trace_id, span_id, parent_span_id, name, service, kind, status,
                       start_ts, duration_ns, attributes, status_description, resource,
                       instrumentation_scope
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'internal', ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
                ))?;
                for span in spans {
                    insert.execute(params![
                        span.trace_id.as_slice(),
                        span.span_id.as_slice(),
                        span.parent_span_id.as_ref().map(|id| id.as_slice()),
                        span.name,
                        span.service(host),
                        span.status(),
                        span.start_ns,
                        span.duration_ns,
                        serde_json::Value::Object(span.attributes.clone()).to_string(),
                        span.ending,
                        serde_json::Value::Object(resource(host, span)).to_string(),
                        scope,
                    ])?;
                }
            }
            transaction.commit().context("store spans")?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        // Each is written whatever became of the others: samples that
        // could not be stored are no reason to lose a minute of records.
        let mut failed = Failures::default();
        failed.note(self.settle());
        failed.note(Self::command(&self.metrics, METRICS_TABLE, "flush"));
        failed.note(Self::command(&self.logs, LOGS_TABLE, "flush"));
        failed.note(Self::command(&self.traces, TRACES_TABLE, "flush"));
        failed.into_result()?;
        // What was waiting to be written is written. A build that ends
        // five thousand processes in a minute leaves that much behind:
        // in the pages SQLite keeps of what it wrote, which it holds on
        // to until it is asked, and in the allocator.
        for connection in [&self.metrics, &self.logs, &self.traces] {
            connection.execute_batch("PRAGMA shrink_memory;")?;
        }
        release_freed_memory();
        Ok(())
    }

    /// One maintenance pass, and what each of its steps took.
    fn pass(&mut self) -> (Result<()>, Vec<(&'static str, f64)>) {
        // Each step is taken whatever became of the ones before it, and
        // fitting the store to its limit last of all: compaction writes
        // before it frees, and is what fails first on a full disk, where
        // giving up the oldest is what makes room.
        let mut failed = Failures::default();
        let mut steps = Vec::new();
        let mut timed = |step: &'static str, started: Instant| {
            steps.push((step, started.elapsed().as_secs_f64()));
            Instant::now()
        };
        let mut at = Instant::now();
        // Vacuuming and cutting back the log are not done in a
        // transaction, and compaction is better not held open by one.
        failed.note(self.settle());
        at = timed("settle", at);
        failed.note(Self::command(&self.metrics, METRICS_TABLE, "compact"));
        at = timed("compact_metrics", at);
        failed.note(Self::command(
            &self.logs,
            LOGS_TABLE,
            &format!("optimize:{OPTIMIZE_BUDGET}"),
        ));
        at = timed("optimize_logs", at);
        failed.note(Self::command(
            &self.traces,
            TRACES_TABLE,
            &format!("optimize:{OPTIMIZE_BUDGET}"),
        ));
        at = timed("optimize_traces", at);
        failed.note(self.give_back());
        at = timed("give_back", at);
        match self.fit() {
            Ok((pruned, fits)) => self.say_pruned(&pruned, fits),
            Err(error) => failed.note::<()>(Err(error)),
        }
        at = timed("fit", at);
        release_freed_memory();
        timed("release", at);
        (failed.into_result(), steps)
    }
}

impl EmbeddedSink {
    /// Whether a maintenance pass has the store. One that has ended gives
    /// it back here.
    fn lent(&mut self) -> bool {
        match &self.running {
            None => return false,
            Some(pass) if !pass.is_finished() => return true,
            Some(_) => {}
        }
        let pass = self.running.take().expect("a pass is running");
        self.take_back(pass);
        false
    }

    /// Wait for a pass that has the store to end.
    fn wait(&mut self) {
        if let Some(pass) = self.running.take() {
            self.take_back(pass);
        }
    }

    fn take_back(&mut self, pass: std::thread::JoinHandle<Pass>) {
        match pass.join() {
            Ok((store, result, steps)) => {
                self.store = Some(store);
                self.ended = Some(result);
                self.steps = steps;
            }
            // The store went with it, and nothing can be written again.
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Store what was written while the store was away.
    fn store_held(&mut self) -> Result<()> {
        if self.held.is_empty() {
            return Ok(());
        }
        let held = std::mem::take(&mut self.held);
        let store = self.store.as_mut().expect("the store is back");
        store.write(&held.host, &held.bodies, &held.events, &held.spans)
    }
}

impl Sink for EmbeddedSink {
    fn encoded(&self) -> [Option<u64>; 3] {
        [Some(self.encoded_samples), None, None]
    }

    fn write(&mut self, host: &str, tick: &Tick) -> Result<()> {
        let Tick {
            metrics,
            events,
            spans,
        } = *tick;
        let body = (!metrics.samples.is_empty()).then(|| prometheus_text(host, metrics));
        if let Some(body) = &body {
            self.encoded_samples += body.len() as u64;
        }
        if self.lent() {
            self.held.host = host.to_string();
            self.held.bodies.extend(body);
            self.held.events.extend_from_slice(events);
            self.held.spans.extend_from_slice(spans);
            return Ok(());
        }
        let mut failed = Failures::default();
        failed.note(self.store_held());
        let store = self.store.as_mut().expect("the store is back");
        failed.note(store.write(host, body.as_slice(), events, spans));
        failed.into_result()
    }

    fn flush(&mut self) -> Result<()> {
        // What the store is written as, it is written at the first flush
        // after a pass gives it back.
        if self.lent() {
            return Ok(());
        }
        let mut failed = Failures::default();
        failed.note(self.store_held());
        failed.note(self.deref_mut().flush());
        failed.into_result()
    }

    fn maintain(&mut self) -> Result<()> {
        if self.lent() {
            return Ok(());
        }
        // What was held is stored before the store is lent again.
        self.store_held()?;
        if !self.background {
            let (result, steps) = self.deref_mut().pass();
            self.steps = steps;
            return result;
        }
        self.lent_footprint = self.footprint();
        let mut store = self.store.take().expect("the store is here");
        #[cfg(test)]
        let gate = self.gate.take();
        let pass = std::thread::Builder::new()
            .name("maintenance".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(gate) = gate {
                    let _ = gate.recv();
                }
                let (result, steps) = store.pass();
                (store, result, steps)
            });
        match pass {
            Ok(pass) => {
                self.running = Some(pass);
                Ok(())
            }
            Err(error) => {
                // The closure, and the store with it, is lost if the
                // thread cannot be made: nothing in std gives it back.
                Err(error).context("start a maintenance pass")
            }
        }
    }

    fn maintenance_running(&mut self) -> Result<bool> {
        if self.lent() {
            return Ok(true);
        }
        self.ended.take().unwrap_or(Ok(())).map(|()| false)
    }

    fn maintenance_steps(&self) -> &[(&'static str, f64)] {
        &self.steps
    }

    fn footprint(&self) -> Option<Footprint> {
        let Some(store) = &self.store else {
            return self.lent_footprint;
        };
        Some(Footprint {
            bytes: store.bytes().ok()?,
            limit: store.limit,
        })
    }

    fn close(&mut self) -> Result<()> {
        self.wait();
        let ended = self.ended.take().unwrap_or(Ok(()));
        self.flush()?;
        for connection in [&self.metrics, &self.logs, &self.traces] {
            // Leave one file per database behind, with nothing in a WAL
            // that a copy of the directory could miss.
            connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        ended
    }

    fn describe(&self) -> String {
        format!("embedded: {}", self.dir.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{labels, no_labels, Event, Level, MetricBatch, Span};
    use crate::testutil::Fixture;
    use serde_json::{Map, Value};

    fn span(id: u8, parent: Option<u8>, name: &str, ok: bool) -> Span {
        let mut attributes = Map::new();
        attributes.insert("process.pid".into(), Value::from(4000 + i64::from(id)));
        attributes.insert(
            "process.command_line".into(),
            Value::from(format!("{name} -x")),
        );
        Span {
            trace_id: [0xab; 16],
            span_id: [id; 8],
            parent_span_id: parent.map(|id| [id; 8]),
            name: name.into(),
            unit: "build.service".into(),
            ok: Some(ok),
            ending: if ok { String::new() } else { "exited 1".into() },
            start_ns: 1_753_000_000_000_000_000 + i64::from(id),
            duration_ns: 2_500_000_000,
            attributes,
        }
    }

    fn options(fixture: &Fixture) -> EmbeddedOptions {
        EmbeddedOptions {
            dir: fixture.path("data"),
            ..EmbeddedOptions::default()
        }
    }

    fn batch(ts: i64, cpu: f64) -> MetricBatch {
        let mut batch = MetricBatch::new(ts);
        batch.push("sys_load1", &no_labels(), 0.25);
        batch.push(
            "proc_cpu_pct",
            &labels(vec![
                ("pid", "42".into()),
                ("comm", "postgres".into()),
                ("proc", "postgres[42]".into()),
            ]),
            cpu,
        );
        batch
    }

    fn event(ts_us: i64, status: &str, level: Level) -> Event {
        let mut fields = Map::new();
        fields.insert("service".into(), Value::from("postgres"));
        fields.insert("status".into(), Value::from(status));
        fields.insert("cpu_seconds".into(), Value::from(1.5));
        Event {
            ts_us,
            level,
            message: format!("postgres[42] ended with {status}"),
            fields,
        }
    }

    #[test]
    fn samples_and_records_survive_a_reopen() {
        let fixture = Fixture::new("embedded_reopen");
        let options = options(&fixture);
        {
            let mut sink = EmbeddedSink::open(&options).unwrap();
            sink.write(
                "host-a",
                &Tick {
                    metrics: &batch(1_753_000_000, 12.5),
                    events: &[],
                    spans: &[],
                },
            )
            .unwrap();
            sink.write(
                "host-a",
                &Tick {
                    metrics: &batch(1_753_000_010, 50.0),
                    events: &[
                        event(1_753_000_010_000_000, "0", Level::Info),
                        event(1_753_000_011_000_000, "SIGSEGV", Level::Error),
                    ],
                    spans: &[
                        span(2, Some(1), "rustc", false),
                        span(1, None, "cargo", true),
                    ],
                },
            )
            .unwrap();
            sink.maintain().unwrap();
            sink.close().unwrap();
        }

        let sink = EmbeddedSink::open(&options).unwrap();
        for connection in [&sink.metrics, &sink.logs, &sink.traces] {
            let mode: i64 = connection
                .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, 2, "incremental");
        }
        let points: Vec<(i64, f64)> = sink
            .metrics
            .prepare(
                "SELECT ts, value FROM metric_samples
                  WHERE name = 'proc_cpu_pct' ORDER BY ts",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // Exposition timestamps are milliseconds; the store's are seconds.
        assert_eq!(points, [(1_753_000_000, 12.5), (1_753_000_010, 50.0)]);

        let stored: String = sink
            .metrics
            .query_row(
                "SELECT labels FROM metric_samples WHERE name = 'proc_cpu_pct' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored["host"], "host-a");
        assert_eq!(stored["proc"], "postgres[42]");

        // The indexed keys select without a scan of the metadata.
        let (level, message, metadata): (String, String, String) = sink
            .logs
            .query_row(
                "SELECT level, message, metadata FROM logs
                  WHERE service = 'postgres' AND status = 'SIGSEGV' AND host = 'host-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(level, "error");
        assert_eq!(message, "postgres[42] ended with SIGSEGV");
        let metadata: Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(metadata["cpu_seconds"], 1.5);
        let records: i64 = sink
            .logs
            .query_row("SELECT count(*) FROM logs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(records, 2);

        // A trace is found by its id, and comes back as a tree.
        type Row = (
            String,
            Vec<u8>,
            Option<Vec<u8>>,
            String,
            String,
            String,
            String,
        );
        let spans: Vec<Row> = sink
            .traces
            .prepare(
                "SELECT name, span_id, parent_span_id, status, status_description,
                        service, attributes
                   FROM traces WHERE trace_id = ?1 ORDER BY start_ts",
            )
            .unwrap()
            .query_map(params![[0xab_u8; 16].as_slice()], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(spans.len(), 2);
        let (cargo, rustc) = (&spans[0], &spans[1]);
        assert_eq!((cargo.0.as_str(), cargo.3.as_str()), ("cargo", "ok"));
        assert_eq!((rustc.0.as_str(), rustc.3.as_str()), ("rustc", "error"));
        assert_eq!(rustc.4, "exited 1");
        assert_eq!(rustc.5, "host-a/build.service");
        assert_eq!(rustc.2.as_deref(), Some(cargo.1.as_slice()));
        // A root has no parent, however the store writes that.
        assert!(cargo.2.as_ref().is_none_or(|id| id.iter().all(|b| *b == 0)));
        let attributes: Value = serde_json::from_str(&rustc.6).unwrap();
        assert_eq!(attributes["process.pid"], 4002);
        assert_eq!(attributes["process.command_line"], "rustc -x");

        // And is found by what ran and how it ended, without its id.
        let failed: i64 = sink
            .traces
            .query_row(
                "SELECT count(*) FROM traces
                  WHERE service = 'host-a/build.service' AND name = 'rustc' AND status = 'error'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failed, 1);
    }

    /// Ten hours of everything, written an hour at a time.
    /// Ten hours of a store. Its rollups are five-minute only: the
    /// samples of the newest hour are what that tier is not yet all made
    /// from, as with the default ladder they are the newest two.
    fn store_of_ten_hours(fixture: &Fixture, limit: Option<u64>) -> EmbeddedSink {
        let options = EmbeddedOptions {
            dir: fixture.path("data"),
            limit,
            rollups: "5m@30d".into(),
            ..EmbeddedOptions::default()
        };
        let mut sink = EmbeddedSink::open(&options).unwrap();
        for hour in 0..10_i64 {
            let begin = 1_753_000_000 + hour * 3600;
            for minute in 0..60 {
                let at = begin + minute * 60;
                let mut metrics = MetricBatch::new(at);
                for series in 0..400 {
                    metrics.push(
                        "proc_cpu_pct",
                        &labels(vec![("proc", format!("worker[{series}]"))]),
                        f64::from(series) + (minute % 7) as f64,
                    );
                }
                let events: Vec<Event> = (0..20)
                    .map(|n| event((at * 1_000_000) + n, "0", Level::Info))
                    .collect();
                let spans: Vec<Span> = (0..20)
                    .map(|n| {
                        let mut span = span(n as u8, None, "sh", true);
                        span.trace_id = [
                            (hour as u8),
                            (minute as u8),
                            n as u8,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            1,
                        ];
                        span.start_ns = at * 1_000_000_000 + i64::from(n);
                        span
                    })
                    .collect();
                sink.write(
                    "host-a",
                    &Tick {
                        metrics: &metrics,
                        events: &events,
                        spans: &spans,
                    },
                )
                .unwrap();
            }
            // As the collector does: flushed each minute, compacted each
            // hour, so a series has a chunk an hour.
            sink.flush().unwrap();
            sink.maintain().unwrap();
        }
        sink
    }

    #[test]
    fn over_its_limit_the_store_gives_up_the_oldest_samples_first_and_records_last() {
        let fixture = Fixture::new("embedded_limit");
        let mut sink = store_of_ten_hours(&fixture, None);
        // Samples first, at no more than they must keep: the day they keep
        // while anything else can give way is the next test's.
        sink.samples_floor = 0;
        let full = sink.bytes().unwrap();
        let hour = |sink: &EmbeddedSink, kind: Kind| -> (i64, i64) {
            let (first, last) = sink.range(kind).unwrap().unwrap();
            (
                (first - 1_753_000_000) / 3600,
                (last - 1_753_000_000) / 3600,
            )
        };
        assert_eq!(hour(&sink, Kind::Samples), (0, 9));
        assert_eq!(hour(&sink, Kind::Records), (0, 9));
        assert_eq!(hour(&sink, Kind::Spans), (0, 9));

        // Under the limit, nothing goes.
        sink.limit = Some(full * 2);
        let (pruned, fits) = sink.fit().unwrap();
        assert!(pruned.is_empty() && fits);

        // A little over: the oldest samples go, and nothing else. Little,
        // because compaction merges a series' hours into one chunk, and
        // the eight hours that can go are under a twentieth of the store.
        sink.limit = Some(full * 98 / 100);
        let (pruned, fits) = sink.fit().unwrap();
        assert!(fits);
        assert!(!pruned.is_empty());
        assert!(pruned.iter().all(|p| p.kind == Kind::Samples), "{pruned:?}");
        assert!(hour(&sink, Kind::Samples).0 > 0);
        assert_eq!(hour(&sink, Kind::Records), (0, 9));
        assert_eq!(hour(&sink, Kind::Spans), (0, 9));
        assert!(sink.bytes().unwrap() <= full * 98 / 100);

        // Far over: samples down to what is kept of them, then spans,
        // rollups, and records down to their last hour, then samples down
        // to what the hourly rollups are not yet made from, whatever the
        // limit.
        sink.limit = Some(1);
        let (pruned, fits) = sink.fit().unwrap();
        assert!(!fits);
        // Samples, spans, the five-minute rollups, the hourly, records.
        let order: Vec<Kind> = pruned.iter().map(|p| p.kind).collect();
        let mut seen = Vec::new();
        for kind in &order {
            if seen.last() != Some(kind) {
                seen.push(*kind);
            }
        }
        // A tier whose merged chunks all reach into the last hours has
        // nothing to give, and is passed over.
        let by_value = [
            Kind::Samples,
            Kind::Spans,
            Kind::Rollups(300),
            Kind::Records,
            Kind::Samples,
        ];
        let mut expected = by_value.iter();
        for kind in &seen {
            assert!(expected.any(|k| k == kind), "{order:?}");
        }
        // Samples may have nothing left to give: what could go went above.
        assert!(
            seen.len() >= 3 && seen.last() == Some(&Kind::Records),
            "{order:?}"
        );
        assert_eq!(hour(&sink, Kind::Samples).0, 8);
        // The last hour, and the chunk that reaches it: pruning is
        // chunk-granular, and a chunk here is an hour.
        for kind in Kind::FILES {
            let (first, last) = sink.range(kind).unwrap().unwrap();
            assert!(last - first <= 2 * 3600, "{kind:?} holds {}s", last - first);
            assert_eq!((last - 1_753_000_000) / 3600, 9, "{kind:?} lost its newest");
        }
        // Two hours of ten of samples, spans, and records; the rollups,
        // whose merged chunks reach into the last hours and stay whole;
        // the series, which are kept until the engine lets them go; and
        // pages the deletes left part full, which vacuum does not take.
        // Measured above what an empty store takes, a page or so for each
        // of the engine's tables: at this size that is half of the
        // whole, and a compact encoding makes it more.
        let left = sink.bytes().unwrap();
        let empty = EmbeddedSink::open(&EmbeddedOptions {
            dir: fixture.path("empty"),
            ..EmbeddedOptions::default()
        })
        .unwrap()
        .bytes()
        .unwrap();
        assert!(
            left - empty < (full - empty) * 2 / 3,
            "{left} of {full}, an empty store {empty}"
        );
        let (first, last) = sink.range(Kind::Rollups(300)).unwrap().unwrap();
        assert!(
            last - first < 9 * 3600,
            "the five-minute tier gave up nothing"
        );

        // What a reader finds is what is left.
        let points: i64 = sink
            .metrics
            .query_row("SELECT count(*) FROM metric_samples", [], |row| row.get(0))
            .unwrap();
        assert!(points > 0 && points <= 2 * 60 * 400, "{points}");
    }

    #[test]
    fn maintenance_fits_the_store_to_its_limit() {
        let fixture = Fixture::new("embedded_limit_maintain");
        let sink = store_of_ten_hours(&fixture, Some(1));
        // The store was made over the limit and then maintained once.
        for kind in Kind::FILES {
            let (first, last) = sink.range(kind).unwrap().unwrap();
            assert!(last - first <= 2 * 3600, "{kind:?}");
        }
        assert!(sink.footprint().unwrap().limit == Some(1));
    }

    #[test]
    fn a_day_of_samples_is_kept_while_anything_else_can_give_way() {
        let fixture = Fixture::new("embedded_limit_day");
        let mut sink = store_of_ten_hours(&fixture, None);
        sink.limit = Some(sink.bytes().unwrap() * 95 / 100);
        let (pruned, _) = sink.fit().unwrap();
        assert!(!pruned.is_empty());
        // Ten hours is less than a day: spans and the rest give way, and
        // every sample stays to rewind to.
        assert!(pruned.iter().all(|p| p.kind != Kind::Samples), "{pruned:?}");
        let (first, _) = sink.range(Kind::Samples).unwrap().unwrap();
        assert_eq!((first - 1_753_000_000) / 3600, 0);
    }

    #[test]
    fn samples_go_last_but_never_before_the_rollups_are_made_from_them() {
        let fixture = Fixture::new("embedded_by_value");
        let sink = EmbeddedSink::open(&options(&fixture)).unwrap();
        // The default ladder: five minutes and an hour.
        assert_eq!(
            sink.by_value().unwrap(),
            [
                (Kind::Samples, SAMPLES_KEPT),
                (Kind::Spans, 3600),
                (Kind::Rollups(300), 3600),
                (Kind::Rollups(3600), 3600),
                (Kind::Records, 3600),
                // The hourly tier makes a bucket an hour after it ends.
                (Kind::Samples, 2 * 3600),
            ]
        );
    }

    #[test]
    fn steps_that_fail_are_all_said_and_do_not_stop_the_rest() {
        let mut failed = Failures::default();
        failed.note::<()>(Ok(()));
        assert!(failed.into_result().is_ok());
        let mut failed = Failures::default();
        failed.note::<()>(Err(anyhow::anyhow!("compact: database or disk is full")));
        failed.note::<()>(Err(anyhow::anyhow!("optimize")));
        let error = format!("{:#}", failed.into_result().unwrap_err());
        assert!(
            error.contains("disk is full") && error.contains("1 more"),
            "{error}"
        );
    }

    fn tick_of(at: i64, series: u32) -> MetricBatch {
        let mut metrics = MetricBatch::new(at);
        for n in 0..series {
            metrics.push(
                "proc_cpu_pct",
                &labels(vec![("proc", format!("worker[{n}]"))]),
                f64::from(n),
            );
        }
        metrics
    }

    fn write_samples(sink: &mut EmbeddedSink, metrics: &MetricBatch) {
        sink.write(
            "host-a",
            &Tick {
                metrics,
                events: &[],
                spans: &[],
            },
        )
        .unwrap();
    }

    #[test]
    fn a_log_a_reader_holds_is_not_fitted_to_the_limit() {
        let fixture = Fixture::new("embedded_wal_held");
        let options = options(&fixture);
        let mut sink = EmbeddedSink::open(&options).unwrap();
        sink.metrics
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        write_samples(&mut sink, &tick_of(1_753_000_000, 200));
        sink.flush().unwrap();

        // A reader in the middle of a read, as watch is.
        let reader = Connection::open(options.dir.join(METRICS_DB)).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .unwrap();
        write_samples(&mut sink, &tick_of(1_753_000_060, 200));
        sink.flush().unwrap();

        sink.checkpoint(&sink.metrics).unwrap();
        assert_eq!(sink.wal_held.get(), [true, false, false]);
        assert!(sink.bytes_to_fit().unwrap() < sink.bytes().unwrap());

        // The reader done, the log is cut back and counted again.
        reader.execute_batch("COMMIT").unwrap();
        sink.checkpoint(&sink.metrics).unwrap();
        assert_eq!(sink.wal_held.get(), [false; 3]);
        assert_eq!(sink.bytes_to_fit().unwrap(), sink.bytes().unwrap());
    }

    #[test]
    fn samples_rolled_back_by_sqlite_are_said_to_be_and_gathering_starts_again() {
        let fixture = Fixture::new("embedded_rolled_back");
        let mut sink = EmbeddedSink::open(&options(&fixture)).unwrap();
        write_samples(&mut sink, &tick_of(1_753_000_000, 5));
        // As SQLite does by itself on a full disk.
        sink.metrics.execute_batch("ROLLBACK").unwrap();
        let error = format!("{:#}", sink.flush().unwrap_err());
        assert!(error.contains("rolled back"), "{error}");
        // The next tick gathers in a transaction of its own, and is kept.
        write_samples(&mut sink, &tick_of(1_753_000_060, 5));
        sink.flush().unwrap();
        assert!(!sink.metrics.is_autocommit() || !sink.gathering);
    }

    #[test]
    fn a_maintenance_pass_says_what_each_step_took() {
        let fixture = Fixture::new("embedded_steps");
        let mut sink = EmbeddedSink::open(&options(&fixture)).unwrap();
        assert!(sink.maintenance_steps().is_empty());
        write_samples(&mut sink, &tick_of(1_753_000_000, 5));
        sink.maintain().unwrap();
        let steps: Vec<&str> = sink
            .maintenance_steps()
            .iter()
            .map(|(step, _)| *step)
            .collect();
        assert_eq!(
            steps,
            [
                "settle",
                "compact_metrics",
                "optimize_logs",
                "optimize_traces",
                "give_back",
                "fit",
                "release"
            ]
        );
        assert!(sink.maintenance_steps().iter().all(|(_, s)| *s >= 0.0));
    }

    #[test]
    fn what_the_samples_cost_encoded_is_counted_as_they_are_encoded() {
        let fixture = Fixture::new("embedded_encoded");
        let mut sink = EmbeddedSink::open(&options(&fixture)).unwrap();
        assert_eq!(sink.encoded(), [Some(0), None, None]);
        let one = tick_of(1_753_000_000, 5);
        let two = tick_of(1_753_000_010, 7);
        write_samples(&mut sink, &one);
        write_samples(&mut sink, &two);
        let bytes =
            (prometheus_text("host-a", &one).len() + prometheus_text("host-a", &two).len()) as u64;
        assert_eq!(sink.encoded(), [Some(bytes), None, None]);
    }

    /// The ticks of one flush interval are one transaction, and so one
    /// chunk a series: a tick each was a chunk a series a tick.
    #[test]
    fn the_ticks_between_two_flushes_are_one_chunk_a_series() {
        let fixture = Fixture::new("embedded_gathering");
        let options = options(&fixture);
        let mut sink = EmbeddedSink::open(&options).unwrap();
        let chunks = |connection: &Connection| -> i64 {
            connection
                .query_row(
                    "SELECT count(*) FROM metric_samples_chunks WHERE resolution = 0",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        for interval in 0..3 {
            for tick in 0..6 {
                let mut metrics = MetricBatch::new(1_753_000_000 + 60 * interval + 10 * tick);
                for series in 0..40 {
                    metrics.push(
                        "proc_cpu_pct",
                        &labels(vec![("proc", format!("worker[{series}]"))]),
                        f64::from(series) + 0.5,
                    );
                }
                sink.write(
                    "host-a",
                    &Tick {
                        metrics: &metrics,
                        events: &[],
                        spans: &[],
                    },
                )
                .unwrap();
            }
            // Another process reads what has been flushed, and no more.
            let reader = Connection::open_with_flags(
                options.dir.join(METRICS_DB),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            timeless_ext::register_telemetry(&reader).unwrap();
            let seen: i64 = reader
                .query_row("SELECT count(*) FROM metric_samples", [], |row| row.get(0))
                .unwrap();
            assert_eq!(seen, interval * 6 * 40);
            sink.flush().unwrap();
            assert_eq!(chunks(&sink.metrics), (interval + 1) * 40);
            let seen: i64 = reader
                .query_row("SELECT count(*) FROM metric_samples", [], |row| row.get(0))
                .unwrap();
            assert_eq!(seen, (interval + 1) * 6 * 40);
        }
        sink.close().unwrap();
    }

    #[test]
    fn what_compaction_frees_is_given_back() {
        let fixture = Fixture::new("embedded_vacuum");
        let mut sink = EmbeddedSink::open(&options(&fixture)).unwrap();
        // Many flushes of a few samples each: many small chunks.
        for tick in 0..120 {
            let mut metrics = MetricBatch::new(1_753_000_000 + 10 * tick);
            for series in 0..40 {
                metrics.push(
                    "proc_cpu_pct",
                    &labels(vec![("proc", format!("worker[{series}]"))]),
                    f64::from(series) + 0.5,
                );
            }
            sink.write(
                "host-a",
                &Tick {
                    metrics: &metrics,
                    events: &[],
                    spans: &[],
                },
            )
            .unwrap();
            sink.flush().unwrap();
        }
        let pages = |sink: &EmbeddedSink, what: &str| -> i64 {
            sink.metrics
                .query_row(&format!("PRAGMA {what}"), [], |row| row.get(0))
                .unwrap()
        };
        let before = pages(&sink, "page_count");

        sink.maintain().unwrap();
        assert_eq!(pages(&sink, "freelist_count"), 0);
        let after = pages(&sink, "page_count");
        assert!(after * 2 < before, "{after} pages, of {before} before");

        // And the log it was all written through holds none of it.
        let log = fixture.path("data").join("metrics.db-wal");
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);

        let points: i64 = sink
            .metrics
            .query_row("SELECT count(*) FROM metric_samples", [], |row| row.get(0))
            .unwrap();
        assert_eq!(points, 120 * 40);
    }

    #[test]
    fn a_store_is_its_owners_to_read() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new("embedded_private");
        let options = options(&fixture);
        let _sink = EmbeddedSink::open(&options).unwrap();
        let mode = fs::metadata(&options.dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        for db in [METRICS_DB, LOGS_DB, TRACES_DB] {
            let mode = fs::metadata(options.dir.join(db))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{db}");
        }
    }

    #[test]
    fn a_store_in_a_directory_its_group_may_read_is_the_groups_to_read() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new("embedded_group");
        let options = options(&fixture);
        fs::DirBuilder::new()
            .mode(0o750)
            .create(&options.dir)
            .unwrap();
        // Whatever the umask; as a service's state directory is made.
        fs::set_permissions(&options.dir, fs::Permissions::from_mode(0o750)).unwrap();
        let mut sink = EmbeddedSink::open(&options).unwrap();
        sink.flush().unwrap();
        for entry in fs::read_dir(&options.dir).unwrap() {
            let entry = entry.unwrap();
            let mode = entry.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640, "{:?}", entry.file_name());
        }
    }

    #[test]
    fn a_directory_has_one_owner() {
        let fixture = Fixture::new("embedded_owner");
        let options = options(&fixture);
        let first = EmbeddedSink::open(&options).unwrap();
        let error = EmbeddedSink::open(&options).err().unwrap().to_string();
        assert!(error.contains("owned by another process"), "{error}");
        drop(first);
        EmbeddedSink::open(&options).unwrap();
    }

    #[test]
    fn table_arguments_cannot_carry_sql() {
        assert_eq!(
            table_argument("retention", "30d").unwrap(),
            "retention='30d'"
        );
        assert_eq!(
            table_argument("rollups", "5m@30d,1h@180d").unwrap(),
            "rollups='5m@30d,1h@180d'"
        );
        assert!(table_argument("retention", "30d'); DROP TABLE logs; --").is_err());
        assert!(table_argument("retention", "").is_err());
    }

    #[test]
    fn what_is_written_while_a_pass_has_the_store_is_stored_when_it_is_back() {
        let fixture = Fixture::new("embedded_background");
        let options = options(&fixture);
        let mut sink = EmbeddedSink::open(&options).unwrap().in_background();
        let (open_gate, gate) = std::sync::mpsc::channel();
        sink.gate = Some(gate);
        let at = 1_753_000_000;
        let tick = |sink: &mut EmbeddedSink, n: i64| {
            sink.write(
                "host-a",
                &Tick {
                    metrics: &tick_of(at + 10 * n, 30),
                    events: &[event((at + 10 * n) * 1_000_000, "0", Level::Info)],
                    spans: &[span(n as u8 + 1, None, "make", true)],
                },
            )
            .unwrap();
        };
        tick(&mut sink, 0);
        sink.flush().unwrap();

        sink.maintain().unwrap();
        // The pass has the store, and waits: ticks go on being taken, and
        // a flush has nothing it can write yet.
        for n in 1..=6 {
            tick(&mut sink, n);
        }
        sink.flush().unwrap();
        assert!(sink.store.is_none());
        assert_eq!(sink.held.bodies.len(), 6);
        assert!(sink.maintenance_running().unwrap());
        assert!(sink.footprint().is_some(), "said from before the pass");
        // Asked again while it runs, a pass is not started twice.
        sink.maintain().unwrap();

        open_gate.send(()).unwrap();
        let started = Instant::now();
        while sink.maintenance_running().unwrap() {
            assert!(started.elapsed().as_secs() < 30, "the pass ends");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(sink
            .maintenance_steps()
            .iter()
            .any(|(step, _)| *step == "compact_metrics"));
        tick(&mut sink, 7);
        sink.flush().unwrap();
        assert!(sink.held.is_empty());

        let count = |connection: &Connection, table: &str| -> i64 {
            connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        assert_eq!(count(&sink.metrics, METRICS_TABLE), 8 * 30);
        assert_eq!(count(&sink.logs, LOGS_TABLE), 8);
        assert_eq!(count(&sink.traces, TRACES_TABLE), 8);
        sink.close().unwrap();
    }

    #[test]
    fn a_pass_still_running_at_close_is_waited_for_and_nothing_is_lost() {
        let fixture = Fixture::new("embedded_background_close");
        let options = options(&fixture);
        {
            let mut sink = EmbeddedSink::open(&options).unwrap().in_background();
            write_samples(&mut sink, &tick_of(1_753_000_000, 30));
            sink.maintain().unwrap();
            write_samples(&mut sink, &tick_of(1_753_000_010, 30));
            sink.close().unwrap();
        }
        let sink = EmbeddedSink::open(&options).unwrap();
        let stored: i64 = sink
            .metrics
            .query_row("SELECT count(*) FROM metric_samples", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored, 60);
    }
}
