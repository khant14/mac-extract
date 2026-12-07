//! Lock-free progress reporting and cancellation shared between workers and the UI.

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use crate::error::{Error, Result, cancelled_io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Preparing = 0,
    Scanning,
    Compressing,
    Extracting,
    Testing,
    Listing,
    Finishing,
}

impl Phase {
    fn from_u8(v: u8) -> Phase {
        match v {
            1 => Phase::Scanning,
            2 => Phase::Compressing,
            3 => Phase::Extracting,
            4 => Phase::Testing,
            5 => Phase::Listing,
            6 => Phase::Finishing,
            _ => Phase::Preparing,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Phase::Preparing => "Preparing",
            Phase::Scanning => "Scanning files",
            Phase::Compressing => "Compressing",
            Phase::Extracting => "Extracting",
            Phase::Testing => "Testing",
            Phase::Listing => "Reading archive",
            Phase::Finishing => "Finishing",
        }
    }
}

/// Shared progress state. All counters are relaxed atomics: cheap to update from
/// many threads and good enough for display purposes.
pub struct Progress {
    total_bytes: AtomicU64,
    done_bytes: AtomicU64,
    total_files: AtomicU64,
    done_files: AtomicU64,
    packed_bytes: AtomicU64,
    phase: AtomicU8,
    cancelled: AtomicBool,
    paused: AtomicBool,
    current: Mutex<String>,
    warnings: Mutex<Vec<String>>,
    errors: Mutex<Vec<String>>,
    started: Instant,
    /// Shared flag handed to codecs that support native cancellation.
    cancel_flag: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub phase: Phase,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub total_files: u64,
    pub done_files: u64,
    pub packed_bytes: u64,
    pub current: String,
    pub elapsed: Duration,
    pub paused: bool,
    pub cancelled: bool,
    pub warnings: usize,
    pub errors: usize,
}

impl Snapshot {
    pub fn fraction(&self) -> f32 {
        if self.total_bytes > 0 {
            (self.done_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        } else if self.total_files > 0 {
            (self.done_files as f64 / self.total_files as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    /// Bytes per second of uncompressed data processed.
    pub fn speed(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs > 0.05 {
            self.done_bytes as f64 / secs
        } else {
            0.0
        }
    }

    pub fn eta(&self) -> Option<Duration> {
        let speed = self.speed();
        if speed <= 0.0 || self.total_bytes == 0 || self.done_bytes == 0 {
            return None;
        }
        let remaining = self.total_bytes.saturating_sub(self.done_bytes) as f64;
        Some(Duration::from_secs_f64(remaining / speed))
    }
}

impl Default for Progress {
    fn default() -> Self {
        Progress {
            total_bytes: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            total_files: AtomicU64::new(0),
            done_files: AtomicU64::new(0),
            packed_bytes: AtomicU64::new(0),
            phase: AtomicU8::new(0),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            current: Mutex::new(String::new()),
            warnings: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
            started: Instant::now(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Progress {
    pub fn new() -> Arc<Progress> {
        Arc::new(Progress::default())
    }

    pub fn set_phase(&self, phase: Phase) {
        self.phase.store(phase as u8, Relaxed);
    }

    pub fn set_totals(&self, bytes: u64, files: u64) {
        self.total_bytes.store(bytes, Relaxed);
        self.total_files.store(files, Relaxed);
    }

    pub fn reset_done(&self) {
        self.done_bytes.store(0, Relaxed);
        self.done_files.store(0, Relaxed);
        self.packed_bytes.store(0, Relaxed);
    }

    #[inline]
    pub fn add_bytes(&self, n: u64) {
        self.done_bytes.fetch_add(n, Relaxed);
    }

    #[inline]
    pub fn add_files(&self, n: u64) {
        self.done_files.fetch_add(n, Relaxed);
    }

    #[inline]
    pub fn add_packed(&self, n: u64) {
        self.packed_bytes.fetch_add(n, Relaxed);
    }

    pub fn done_bytes(&self) -> u64 {
        self.done_bytes.load(Relaxed)
    }

    /// Record the item currently being processed. Never blocks: if another thread
    /// is updating the name right now, this update is simply dropped.
    pub fn set_current(&self, name: &str) {
        if let Ok(mut cur) = self.current.try_lock() {
            cur.clear();
            cur.push_str(name);
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
        self.cancel_flag.store(true, Relaxed);
        self.paused.store(false, Relaxed);
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel_flag.clone()
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Relaxed)
    }

    /// Cooperative cancellation / pause point.
    #[inline]
    pub fn checkpoint(&self) -> Result<()> {
        if self.paused.load(Relaxed) {
            self.wait_while_paused();
        }
        if self.cancelled.load(Relaxed) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    /// Same as [`checkpoint`](Self::checkpoint) but for use inside `Read`/`Write` impls.
    #[inline]
    pub fn io_checkpoint(&self) -> io::Result<()> {
        if self.paused.load(Relaxed) {
            self.wait_while_paused();
        }
        if self.cancelled.load(Relaxed) {
            return Err(cancelled_io());
        }
        Ok(())
    }

    #[cold]
    fn wait_while_paused(&self) {
        while self.paused.load(Relaxed) && !self.cancelled.load(Relaxed) {
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    pub fn warn(&self, msg: impl Into<String>) {
        if let Ok(mut w) = self.warnings.lock() {
            if w.len() < 10_000 {
                w.push(msg.into());
            }
        }
    }

    /// Record a per-item failure (e.g. CRC error) without aborting the operation.
    pub fn error(&self, msg: impl Into<String>) {
        if let Ok(mut e) = self.errors.lock() {
            if e.len() < 10_000 {
                e.push(msg.into());
            }
        }
    }

    pub fn errors(&self) -> Vec<String> {
        self.errors.lock().map(|e| e.clone()).unwrap_or_default()
    }

    pub fn error_count(&self) -> usize {
        self.errors.lock().map(|e| e.len()).unwrap_or(0)
    }

    pub fn warnings(&self) -> Vec<String> {
        self.warnings.lock().map(|w| w.clone()).unwrap_or_default()
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            phase: Phase::from_u8(self.phase.load(Relaxed)),
            total_bytes: self.total_bytes.load(Relaxed),
            done_bytes: self.done_bytes.load(Relaxed),
            total_files: self.total_files.load(Relaxed),
            done_files: self.done_files.load(Relaxed),
            packed_bytes: self.packed_bytes.load(Relaxed),
            current: self.current.lock().map(|c| c.clone()).unwrap_or_default(),
            elapsed: self.started.elapsed(),
            paused: self.paused.load(Relaxed),
            cancelled: self.cancelled.load(Relaxed),
            warnings: self.warnings.lock().map(|w| w.len()).unwrap_or(0),
            errors: self.errors.lock().map(|e| e.len()).unwrap_or(0),
        }
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Turn an error from an aborted operation into `Cancelled` if the user cancelled.
    pub fn map_err(&self, e: Error) -> Error {
        if self.is_cancelled() { Error::Cancelled } else { e }
    }
}
