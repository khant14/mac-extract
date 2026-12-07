//! An ordered work queue: jobs run in parallel, results come back in submission order.
//! Used by the chunked parallel compressors (gzip, bzip2, zip).

use std::{collections::VecDeque, io, sync::Arc};

use crossbeam_channel::{Receiver, bounded};

pub struct OrderedPool<T: Send + 'static> {
    pool: Arc<rayon::ThreadPool>,
    pending: VecDeque<Receiver<io::Result<T>>>,
    max_inflight: usize,
}

impl<T: Send + 'static> OrderedPool<T> {
    pub fn new(threads: usize, max_inflight: usize) -> io::Result<Self> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .thread_name(|i| format!("mx-worker-{i}"))
            .build()
            .map_err(io::Error::other)?;
        Ok(OrderedPool {
            pool: Arc::new(pool),
            pending: VecDeque::new(),
            max_inflight: max_inflight.max(1),
        })
    }

    pub fn with_pool(pool: Arc<rayon::ThreadPool>, max_inflight: usize) -> Self {
        OrderedPool {
            pool,
            pending: VecDeque::new(),
            max_inflight: max_inflight.max(1),
        }
    }

    /// Queue a job. When the window is full, first waits for (and returns) the oldest result.
    pub fn submit<F>(&mut self, job: F) -> Option<io::Result<T>>
    where
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        let ready = if self.pending.len() >= self.max_inflight { self.pop() } else { None };
        let (tx, rx) = bounded(1);
        self.pool.spawn(move || {
            let _ = tx.send(job());
        });
        self.pending.push_back(rx);
        ready
    }

    /// Wait for the oldest outstanding job.
    pub fn pop(&mut self) -> Option<io::Result<T>> {
        let rx = self.pending.pop_front()?;
        Some(match rx.recv() {
            Ok(r) => r,
            Err(_) => Err(io::Error::other("worker thread panicked")),
        })
    }

    /// Return the oldest result only if it is already finished.
    pub fn try_pop(&mut self) -> Option<io::Result<T>> {
        let front = self.pending.front()?;
        match front.try_recv() {
            Ok(r) => {
                self.pending.pop_front();
                Some(r)
            }
            Err(crossbeam_channel::TryRecvError::Empty) => None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.pending.pop_front();
                Some(Err(io::Error::other("worker thread panicked")))
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }
}
