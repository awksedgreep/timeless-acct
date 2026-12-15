//! Where samples and accounting records go.

#[cfg(feature = "embedded")]
pub mod embedded;
#[cfg(feature = "http")]
pub mod http;
pub mod stdout;

use anyhow::Result;

use crate::model::{Event, MetricBatch, Span};

/// What one tick produced.
pub struct Tick<'a> {
    pub metrics: &'a MetricBatch,
    /// Accounting records.
    pub events: &'a [Event],
    pub spans: &'a [Span],
}

impl Tick<'_> {
    pub fn is_empty(&self) -> bool {
        self.metrics.samples.is_empty() && self.events.is_empty() && self.spans.is_empty()
    }
}

pub trait Sink {
    /// Store what one tick produced.
    fn write(&mut self, host: &str, tick: &Tick) -> Result<()>;

    /// Make everything written so far survive a crash.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// Compaction, rollups, retention: the work a store needs done now and
    /// then, and that nothing else will do for an embedded one.
    fn maintain(&mut self) -> Result<()> {
        Ok(())
    }

    /// The last flush, and whatever a clean shutdown owes the store.
    fn close(&mut self) -> Result<()> {
        self.flush()
    }

    /// A line for the startup banner.
    fn describe(&self) -> String;

    /// What the sink holds on disk, and what it may: for a sink that has
    /// a disk.
    fn footprint(&self) -> Option<Footprint> {
        None
    }

    /// The bytes of each plane's bodies (metrics, logs, traces) this sink
    /// has encoded so far, for each it encodes: what the collector says it
    /// would cost on the wire is then counted from them, rather than from
    /// encoding a tick a second time.
    fn encoded(&self) -> [Option<u64>; 3] {
        [None; 3]
    }

    /// Whether the pass `maintain` started is still going, for a sink that
    /// maintains in the background. A pass that has ended says here how
    /// it went, once.
    fn maintenance_running(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// How long each step of the last maintenance pass took, in seconds,
    /// in the order they were taken; empty for a sink that has none.
    fn maintenance_steps(&self) -> &[(&'static str, f64)] {
        &[]
    }
}

/// What a store takes on disk, in bytes, and what it is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footprint {
    pub bytes: u64,
    pub limit: Option<u64>,
}
