//! Runs jobs on several threads and writes their outputs in the order of the jobs.

use std::collections::BTreeMap;
use std::iter;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Condvar, Mutex};
use std::thread;

/// The outputs of a run, which its workers share.
struct Outputs<O, W, E> {
    /// The outputs that no job uses.
    free: Vec<O>,
    /// The outputs that wait for their turn to be written, by the number of their job.
    parked: BTreeMap<usize, O>,
    /// The number of the job whose output is written next.
    next: usize,
    /// `None` while a worker writes, and after the last write if that failed.
    write: Option<W>,
    /// The error from `write` or the panic that ended the run early.
    stopped: Option<thread::Result<Result<(), E>>>,
}

impl<O, W, E> Outputs<O, W, E> {
    /// Takes the output whose turn it is, if its job is done.
    fn take_next(&mut self) -> Option<O> {
        let output = self.parked.remove(&self.next)?;
        self.next += 1;
        Some(output)
    }
}

/// Runs the jobs that `claim` returns, until it returns `None`, on the calling thread and
/// `workers - 1` threads more, or fewer if the system refuses some.
///
/// - `claim` returns the next job. One worker calls it at a time.
/// - `work` does a job, while other workers do theirs. It gets an output that can still hold what
///   an earlier job left there, so that its memory is reused.
/// - `write` gets each output, in the order in which `claim` returned the jobs. One worker calls
///   it at a time, and the others go on with their jobs. Its first error ends the run.
///
/// Each worker also has a scratch value of its own for `claim` and `work`.
///
/// A worker doesn't wait for the turn of its output: it parks it for the worker that writes, and
/// goes on with the next job. There are two outputs for each worker, and only a worker that finds
/// none of them free waits.
///
/// A panic in a closure ends the run too, once the outputs of the jobs before it are written, and
/// goes on in the caller.
pub(crate) fn run<S: Default, J, O: Default + Send, E: Send>(
    workers: usize,
    mut claim: impl FnMut(&mut S) -> Option<J> + Send,
    work: impl Fn(J, &mut S, &mut O) + Sync,
    write: impl FnMut(&mut O) -> Result<(), E> + Send,
) -> Result<(), E> {
    // Numbers the jobs. `None` after the last one, so that no worker asks for more.
    let mut numbers = Some(0..);
    let next_job = Mutex::new(move |scratch: &mut S| {
        let number = numbers.as_mut()?.next()?;
        let job = claim(scratch);
        if job.is_none() {
            numbers = None;
        }
        Some((number, job?))
    });
    let count = if workers > 1 { 2 * workers } else { 1 };
    // Nothing panics while it holds this lock.
    let outputs = Mutex::new(Outputs {
        free: iter::repeat_with(O::default).take(count).collect(),
        parked: BTreeMap::new(),
        next: 0,
        write: Some(write),
        stopped: None,
    });
    // Notified when an output becomes free, and when the run stops.
    let freed = Condvar::new();

    let run_jobs = || {
        let mut scratch = S::default();
        loop {
            let mut shared = freed
                .wait_while(outputs.lock().unwrap(), |outputs| {
                    outputs.free.is_empty() && outputs.stopped.is_none()
                })
                .unwrap();
            let (Some(mut output), None) = (shared.free.pop(), &shared.stopped) else {
                return Ok(());
            };
            drop(shared);

            // If the lock is poisoned, `claim` panicked on another worker.
            let claimed = (next_job.lock().ok()).and_then(|mut next_job| next_job(&mut scratch));
            let Some((number, job)) = claimed else {
                // Its output goes with it. There is one for each worker, so none has to wait for
                // this one.
                return Ok(());
            };
            work(job, &mut scratch, &mut output);

            let mut shared = outputs.lock().unwrap();
            shared.parked.insert(number, output);
            // Without `write`, another worker is writing. It looks for the next output under this
            // lock before it gives `write` back, so it finds the one just parked.
            let Some(mut write) = shared.write.take() else {
                continue;
            };
            while let Some(mut output) = shared.take_next() {
                drop(shared);
                write(&mut output)?;
                shared = outputs.lock().unwrap();
                shared.free.push(output);
                freed.notify_one();
            }
            shared.write = Some(write);
        }
    };
    let worker = || {
        let result = catch_unwind(AssertUnwindSafe(run_jobs));
        if !matches!(result, Ok(Ok(()))) {
            outputs.lock().unwrap().stopped.get_or_insert(result);
            freed.notify_all();
        }
    };
    thread::scope(|scope| {
        for _ in 1..workers {
            if (thread::Builder::new().spawn_scoped(scope, worker)).is_err() {
                break;
            }
        }
        worker();
    });

    match outputs.into_inner().unwrap().stopped {
        None => Ok(()),
        Some(Ok(result)) => result,
        Some(Err(panic)) => resume_unwind(panic),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    /// Calls `run` on a thread of its own and returns its panic as an error. A run that doesn't
    /// end fails the test instead of hanging it.
    fn ends<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> thread::Result<T> {
        let (done, ended) = channel::<()>();
        let thread = thread::spawn(move || {
            let _done = done;
            run()
        });
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(30)),
            Err(RecvTimeoutError::Disconnected),
            "the run doesn't end"
        );
        thread.join()
    }

    /// Runs the numbers of `jobs` on `workers` threads, with `work` for each, and returns those
    /// written.
    fn numbers_written(
        workers: usize,
        mut jobs: Range<usize>,
        work: impl Fn(usize) + Sync,
    ) -> Vec<usize> {
        let mut written = Vec::new();
        let Ok(()) = run(
            workers,
            |_: &mut ()| jobs.next(),
            |job, _, output| {
                work(job);
                *output = job;
            },
            |output| {
                written.push(*output);
                Ok::<_, Infallible>(())
            },
        );
        written
    }

    #[test]
    fn writes_in_order_however_long_each_job_takes() {
        let written = ends(|| {
            numbers_written(4, 0..200, |job| {
                thread::sleep(Duration::from_micros([2000, 0, 300, 0, 50, 0, 0][job % 7]));
            })
        });
        assert_eq!(written.unwrap(), Vec::from_iter(0..200));
    }

    #[test]
    fn goes_on_with_the_next_jobs_while_the_first_one_is_slow() {
        // The first job ends after as many others as there are outputs for. They would never end
        // if a worker waited for the turn of its output.
        let written = ends(|| {
            let others = AtomicUsize::new(0);
            numbers_written(3, 0..50, |job| {
                if job == 0 {
                    while others.load(Ordering::Relaxed) < 5 {
                        thread::yield_now();
                    }
                }
                others.fetch_add(1, Ordering::Relaxed);
            })
        });
        assert_eq!(written.unwrap(), Vec::from_iter(0..50));
    }

    #[test]
    fn uses_as_many_threads_as_there_are_workers() {
        // Each of the first four jobs waits for the other three.
        let written = ends(|| {
            let barrier = Barrier::new(4);
            numbers_written(4, 0..4, |_| {
                barrier.wait();
            })
        });
        assert_eq!(written.unwrap(), [0, 1, 2, 3]);
    }

    #[test]
    fn ends_with_fewer_jobs_than_workers() {
        for jobs in 0..4 {
            let written = ends(move || numbers_written(8, 0..jobs, |_| {}));
            assert_eq!(written.unwrap(), Vec::from_iter(0..jobs));
        }
    }

    #[test]
    fn asks_for_no_job_after_the_last_one() {
        let claims = ends(|| {
            let mut claims = 0;
            let claim = |_: &mut ()| {
                claims += 1;
                (claims <= 10).then_some(())
            };
            let Ok(()) = run(4, claim, |_, _, _: &mut ()| {}, |_| Ok::<_, Infallible>(()));
            claims
        });
        assert_eq!(claims.unwrap(), 11);
    }

    #[test]
    fn one_worker_runs_on_the_calling_thread_with_one_output() {
        let caller = thread::current().id();
        let mut jobs = 0..5;
        let mut last = Vec::new();
        let result = run(
            1,
            |scratch: &mut Vec<usize>| {
                assert_eq!(thread::current().id(), caller);
                scratch.push(0);
                jobs.next()
            },
            |job, scratch, output: &mut Vec<usize>| {
                assert_eq!(thread::current().id(), caller);
                assert_eq!(scratch.len(), job + 1);
                output.push(job);
            },
            |output| {
                assert_eq!(thread::current().id(), caller);
                last.clone_from(output);
                Ok::<_, Infallible>(())
            },
        );
        assert_eq!(result, Ok(()));
        // The one output kept what each job added to it.
        assert_eq!(last, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn an_error_ends_the_run_and_nothing_is_written_after_it() {
        for workers in [1, 2, 4] {
            let (result, written) = ends(move || {
                // The run ends although there is always another job.
                let mut jobs = 0..;
                let mut written = Vec::new();
                let result = run(
                    workers,
                    |_: &mut ()| jobs.next(),
                    |job, _, output| *output = job,
                    |output| {
                        written.push(*output);
                        if *output == 20 { Err("full") } else { Ok(()) }
                    },
                );
                (result, written)
            })
            .unwrap();
            assert_eq!(result, Err("full"));
            assert_eq!(written, Vec::from_iter(0..=20));
        }
    }

    #[test]
    fn a_panic_ends_the_run_and_reaches_the_caller() {
        // Which closure panics, and whether on the calling thread or on one that `run` started.
        for closure in ["claim", "work", "write"] {
            for (workers, on_caller) in [(1, true), (4, true), (4, false)] {
                let written = Arc::new(Mutex::new(Vec::new()));
                let output = Arc::clone(&written);
                let panic = ends(move || {
                    let caller = thread::current().id();
                    let panicked = AtomicBool::new(false);
                    let check = |name, job| {
                        if name == closure
                            && job >= 20
                            && (thread::current().id() == caller) == on_caller
                            && !panicked.swap(true, Ordering::Relaxed)
                        {
                            std::panic::panic_any(job);
                        }
                    };
                    // The run ends although there is always another job.
                    let mut jobs = 0..;
                    run(
                        workers,
                        |_: &mut ()| jobs.next().inspect(|&job| check("claim", job)),
                        |job, _, output| {
                            check("work", job);
                            *output = job;
                        },
                        |output| {
                            check("write", *output);
                            written.lock().unwrap().push(*output);
                            Ok::<_, Infallible>(())
                        },
                    )
                });
                // The jobs before the one that panicked are written, and none after it.
                let job: usize = *panic.unwrap_err().downcast().unwrap();
                assert_eq!(*output.lock().unwrap(), Vec::from_iter(0..job), "{closure}");
            }
        }
    }
}
