//! A small work queue for file-system trees.
//!
//! Every file-system call is a round trip through the drive's filters (an
//! antivirus above all), so walking or deleting a tree on one thread mostly
//! waits. Jobs here may queue more jobs, and the run ends when none is left.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// The most threads a run uses: past this the file system's own locks dominate
/// and the rest of the machine would only get less responsive.
const MAX_WORKERS: usize = 8;

/// How many threads a run uses on this machine.
pub fn workers() -> usize {
    thread::available_parallelism()
        .map_or(4, |count| count.get())
        .clamp(2, MAX_WORKERS)
}

struct State<J> {
    jobs: Vec<J>,
    /// Jobs queued or running; the run is over when this reaches zero.
    outstanding: usize,
}

/// The jobs of one [`run`], which a job can add to.
pub struct Queue<J> {
    state: Mutex<State<J>>,
    /// Signalled when a job is queued, and when the run is over.
    work: Condvar,
    /// Signalled when the run is over.
    done: Condvar,
}

impl<J> Queue<J> {
    fn lock(&self) -> MutexGuard<'_, State<J>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `job`. The newest job runs first, which keeps the walk
    /// depth-first and the queue short.
    pub fn push(&self, job: J) {
        let mut state = self.lock();
        state.outstanding += 1;
        state.jobs.push(job);
        drop(state);
        self.work.notify_one();
    }

    /// Takes the next job, waiting while running jobs may still queue one.
    fn next(&self) -> Option<J> {
        let mut state = self.lock();
        loop {
            if let Some(job) = state.jobs.pop() {
                return Some(job);
            }
            if state.outstanding == 0 {
                return None;
            }
            state = self
                .work
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Counts a job as finished when dropped, so a panicking job cannot leave the
/// other threads waiting for it.
struct Finished<'a, J>(&'a Queue<J>);

impl<J> Drop for Finished<'_, J> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.outstanding -= 1;
        if state.outstanding == 0 {
            drop(state);
            self.0.work.notify_all();
            self.0.done.notify_all();
        }
    }
}

/// Runs `jobs`, and every job they queue, on `workers` threads. Returns when
/// all are finished; until then `tick` runs on the calling thread every
/// `tick_every`.
pub fn run<J: Send>(
    workers: usize,
    jobs: Vec<J>,
    work: impl Fn(J, &Queue<J>) + Sync,
    tick_every: Duration,
    tick: &mut dyn FnMut(),
) {
    let queue = Queue {
        state: Mutex::new(State {
            outstanding: jobs.len(),
            jobs,
        }),
        work: Condvar::new(),
        done: Condvar::new(),
    };
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some(job) = queue.next() {
                    let _finished = Finished(&queue);
                    work(job, &queue);
                }
            });
        }
        loop {
            let state = queue.lock();
            if state.outstanding == 0 {
                break;
            }
            let (state, wait) = queue
                .done
                .wait_timeout(state, tick_every)
                .unwrap_or_else(PoisonError::into_inner);
            drop(state);
            if wait.timed_out() {
                tick();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn jobs_queued_by_jobs_all_run_before_it_returns() {
        let ran = AtomicUsize::new(0);
        run(
            4,
            vec![6u32],
            |depth, queue| {
                ran.fetch_add(1, Ordering::Relaxed);
                for _ in 0..if depth == 0 { 0 } else { 3 } {
                    queue.push(depth - 1);
                }
            },
            Duration::from_millis(1),
            &mut || {},
        );
        // 3^0 + 3^1 + … + 3^6.
        assert_eq!(ran.into_inner(), 1093);
    }

    #[test]
    fn no_jobs_is_an_empty_run() {
        run(
            2,
            Vec::<()>::new(),
            |_, _| {},
            Duration::from_millis(1),
            &mut || {},
        );
    }
}
