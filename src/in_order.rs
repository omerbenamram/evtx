//! Runs jobs on several threads and writes their outputs in the order of the jobs.

use std::any::Any;
use std::collections::BTreeMap;
use std::iter;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;

/// What ends a run early.
enum Failure<E> {
    /// The error that `write` returned.
    Error(E),
    /// The payload of a panic in one of the closures.
    Panic(Box<dyn Any + Send>),
}

/// Calls `f` and returns its panic as a failure.
fn catch<T, E>(f: impl FnOnce() -> T) -> Result<T, Failure<E>> {
    catch_unwind(AssertUnwindSafe(f)).map_err(Failure::Panic)
}

/// The outputs of a run, which its workers share.
struct Outputs<O, W, E> {
    /// The outputs that no job uses.
    free: Vec<O>,
    /// The outputs that wait for their turn to be written, by the number of their job.
    parked: BTreeMap<u64, O>,
    /// The number of the job whose output is written next.
    next: u64,
    /// `None` while a worker writes, and after the last write if that failed.
    write: Option<W>,
    /// The failure of the earliest job that failed so far, with the number of that job.
    failure: Option<(u64, Failure<E>)>,
}

impl<O, W, E> Outputs<O, W, E> {
    /// Takes the output whose turn it is and the number of its job, if that job is done.
    fn take_next(&mut self) -> Option<(u64, O)> {
        let number = self.next;
        let output = self.parked.remove(&number)?;
        self.next += 1;
        Some((number, output))
    }

    /// Records the failure of job `number`, and returns the failure that doesn't count: the one
    /// of the later job, if two have failed.
    fn fail(&mut self, number: u64, failure: Failure<E>) -> Option<(u64, Failure<E>)> {
        match &self.failure {
            Some((earliest, _)) if *earliest < number => Some((number, failure)),
            _ => self.failure.replace((number, failure)),
        }
    }
}

/// Runs the jobs that `claim` returns, until it returns `None`, on the calling thread and
/// `workers - 1` threads more, or fewer if the system refuses some.
///
/// - `claim` returns the next job. One worker calls it at a time.
/// - `work` does a job, while other workers do theirs. It gets an output that can still hold what
///   `write` left there after an earlier job, so that its memory is reused.
/// - `write` gets each output, in the order in which `claim` returned the jobs. One worker calls
///   it at a time, and the others go on with their jobs.
///
/// Each worker also has a scratch value of its own for `claim` and `work`.
///
/// A worker doesn't wait for the turn of its output: it parks it for the worker that writes, and
/// goes on with the next job. There are two outputs for each worker, and only a worker that finds
/// none of them free waits. A single worker needs none of this: it writes each output itself, and
/// uses one output for all jobs.
///
/// An error from `write` or a panic in a closure ends the run. No job starts after that. The jobs
/// that have started are finished, and the outputs of the jobs before the failed one are written.
/// Then the error is returned, or the panic goes on in the caller. When more than one job fails,
/// the caller gets the failure of the earliest one, whichever came first. That is the failure that
/// a single worker would have met. A panic in `claim` counts as a failure of the job that it would
/// have returned.
///
/// Only the three closures are watched for a panic. `S::default()` or a destructor that panics on
/// a thread of the run ends that thread alone, and the caller gets the panic of
/// [`thread::scope`] in place of its own once the other workers are done.
pub(crate) fn run<S: Default, J, O: Default + Send, E: Send>(
    workers: usize,
    mut claim: impl FnMut(&mut S) -> Option<J> + Send,
    work: impl Fn(J, &mut S, &mut O) + Sync,
    mut write: impl FnMut(&mut O) -> Result<(), E> + Send,
) -> Result<(), E> {
    if workers <= 1 {
        let mut scratch = S::default();
        let mut output = O::default();
        while let Some(job) = claim(&mut scratch) {
            work(job, &mut scratch, &mut output);
            write(&mut output)?;
        }
        return Ok(());
    }

    // The number of the next job. `None` after the last one and after a panic, so that no worker
    // asks for more.
    let mut next_number = Some(0);
    let next_job = Mutex::new(move |scratch: &mut S| {
        let number = next_number.take()?;
        let job = catch(|| claim(scratch)).transpose()?;
        if job.is_ok() {
            next_number = Some(number + 1);
        }
        Some((number, job))
    });
    // Nothing panics while it holds this lock.
    let outputs = Mutex::new(Outputs {
        free: iter::repeat_with(O::default).take(2 * workers).collect(),
        parked: BTreeMap::new(),
        next: 0,
        write: Some(write),
        failure: None,
    });
    // Notified when an output becomes free, and when the run stops.
    let freed = Condvar::new();
    // Whether there is a failure, for a worker that doesn't hold the lock of the outputs.
    let stopped = AtomicBool::new(false);

    let fail = |number, failure| {
        let ignored = outputs.lock().unwrap().fail(number, failure);
        stopped.store(true, Ordering::Relaxed);
        freed.notify_all();
        // Its destructor can be the caller's code, so it runs without the lock.
        drop(ignored);
    };
    let worker = || {
        let mut scratch = S::default();
        loop {
            let mut shared = freed
                .wait_while(outputs.lock().unwrap(), |outputs| {
                    outputs.free.is_empty() && outputs.failure.is_none()
                })
                .unwrap();
            let (Some(mut output), None) = (shared.free.pop(), &shared.failure) else {
                return;
            };
            drop(shared);

            let mut claim_next = next_job.lock().unwrap();
            // The run can have stopped while this worker waited for the lock.
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let claimed = claim_next(&mut scratch);
            drop(claim_next);
            let Some((number, job)) = claimed else {
                // Its output goes with it. There is one for each worker, so none has to wait for
                // this one.
                return;
            };
            let done = job.and_then(|job| catch(|| work(job, &mut scratch, &mut output)));
            if let Err(failure) = done {
                return fail(number, failure);
            }

            let mut shared = outputs.lock().unwrap();
            shared.parked.insert(number, output);
            // Without `write`, another worker is writing. It looks for the next output under this
            // lock before it gives `write` back, so it finds the one just parked.
            let Some(mut write) = shared.write.take() else {
                continue;
            };
            while let Some((number, mut output)) = shared.take_next() {
                drop(shared);
                let written = catch(|| write(&mut output));
                if let Err(failure) = written.and_then(|result| result.map_err(Failure::Error)) {
                    return fail(number, failure);
                }
                shared = outputs.lock().unwrap();
                shared.free.push(output);
                freed.notify_one();
            }
            shared.write = Some(write);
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

    match outputs.into_inner().unwrap().failure {
        None => Ok(()),
        Some((_, Failure::Error(err))) => Err(err),
        Some((_, Failure::Panic(panic))) => resume_unwind(panic),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::ops::Range;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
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

    /// An output that tells when it is dropped, by closing the channel of its sender. `run` drops
    /// the output of a job that failed after it recorded the failure.
    type Tells = Option<Sender<()>>;

    /// Runs three jobs on two threads. The closure `first.0` fails for job `first.1`, and
    /// `second.0` for job `second.1` once the run has recorded the first failure. `write` fails
    /// with an error and the others with a panic. Both failures are the number of the job.
    fn both_fail(
        first: (&'static str, usize),
        second: (&'static str, usize),
    ) -> thread::Result<Result<(), usize>> {
        ends(move || {
            let (reach, reached) = channel::<()>();
            let (record, recorded) = channel::<()>();
            let (reached, recorded) = (Mutex::new(reached), Mutex::new(recorded));
            let record = Mutex::new(Some(record));
            // Whether the closure has to fail for this job. Returns when it is its turn.
            let fails = |closure, job, output: Option<&mut Tells>| {
                if (closure, job) == first {
                    // The second one has started, so the first failure can't keep it from that.
                    reached.lock().unwrap().recv().unwrap();
                    *output.unwrap() = record.lock().unwrap().take();
                } else if (closure, job) == second {
                    reach.send(()).unwrap();
                    recorded.lock().unwrap().recv().unwrap_err();
                } else {
                    return false;
                }
                true
            };
            let mut jobs = 0..3;
            let mut written = 0..3;
            run(
                2,
                |_: &mut ()| {
                    jobs.next().inspect(|&job| {
                        if fails("claim", job, None) {
                            std::panic::panic_any(job);
                        }
                    })
                },
                |job, _, output| {
                    if fails("work", job, Some(output)) {
                        std::panic::panic_any(job);
                    }
                },
                |output| {
                    let job = written.next().unwrap();
                    if fails("write", job, Some(output)) {
                        Err(job)
                    } else {
                        Ok(())
                    }
                },
            )
        })
    }

    #[test]
    fn an_error_wins_over_the_panic_of_a_later_job() {
        for (first, second) in [
            (("write", 0), ("work", 1)),
            (("work", 1), ("write", 0)),
            (("write", 0), ("claim", 1)),
        ] {
            let result = both_fail(first, second);
            assert_eq!(result.unwrap(), Err(0), "{first:?} before {second:?}");
        }
    }

    #[test]
    fn the_panic_of_the_earliest_job_wins() {
        for (first, second) in [(("work", 1), ("work", 2)), (("work", 2), ("work", 1))] {
            let panic = both_fail(first, second).unwrap_err();
            let job: usize = *panic.downcast().unwrap();
            assert_eq!(job, 1, "{first:?} before {second:?}");
        }
    }

    #[test]
    fn a_stopped_run_starts_no_new_job() {
        /// All three workers start before any of them asks for a job.
        struct Started;
        impl Default for Started {
            fn default() -> Self {
                static ALL: Barrier = Barrier::new(3);
                ALL.wait();
                Started
            }
        }

        // One worker claims job 1, and holds the lock for that, from before the write of job 0
        // fails until after the failure is recorded. The third worker most likely waits for the
        // lock then. If it does not, it finds the run stopped earlier, and the test passes too.
        for _ in 0..20 {
            let (result, claims) = ends(|| {
                let (reach, reached) = channel::<()>();
                let (record, recorded) = channel::<()>();
                let (reached, recorded) = (Mutex::new(reached), Mutex::new(recorded));
                let mut record = Some(record);
                let mut claims = 0;
                let result = run(
                    3,
                    |_: &mut Started| {
                        claims += 1;
                        if claims == 2 {
                            reach.send(()).unwrap();
                            recorded.lock().unwrap().recv().unwrap_err();
                        }
                        Some(())
                    },
                    |(), _, _| {},
                    |output: &mut Tells| {
                        reached.lock().unwrap().recv().unwrap();
                        *output = record.take();
                        Err("full")
                    },
                );
                (result, claims)
            })
            .unwrap();
            assert_eq!(result, Err("full"));
            assert_eq!(claims, 2);
        }
    }
}
