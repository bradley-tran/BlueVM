//! Work for several threads, with its results in the original order.
use anyhow::{Result, anyhow};
use std::{
    sync::{
        Mutex, PoisonError,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
};

/// More threads would only wait for the drive.
const WORKERS: usize = 8;

/// `produce` runs on its own thread and hands over each job. It can stop as soon
/// as that returns false. `consume` runs on the thread of the caller, which can
/// then report progress. Only a few jobs are in memory at any time.
pub fn run<J: Send, R: Send, W: FnMut(J) -> Result<R> + Send>(
    produce: impl FnOnce(&mut dyn FnMut(J) -> bool) -> Result<()> + Send,
    worker: impl Fn() -> Result<W>,
    mut consume: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    let count = thread::available_parallelism().map_or(1, |n| n.get().min(WORKERS));
    let workers = (0..count).map(|_| worker()).collect::<Result<Vec<_>>>()?;
    type Job<J, R> = (J, SyncSender<Result<R>>);
    let (jobs, queue) = sync_channel::<Job<J, R>>(count);
    // The order of the results is that of their channels.
    let (order, results) = sync_channel::<Receiver<Result<R>>>(2 * count);
    let queue = Mutex::new(queue);
    let next = || queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
    thread::scope(|scope| {
        let producer = scope.spawn(move || {
            produce(&mut |job| {
                let (result, receiver) = sync_channel(1);
                order.send(receiver).is_ok() && jobs.send((job, result)).is_ok()
            })
        });
        for mut work in workers {
            scope.spawn(move || {
                while let Ok((job, result)) = next() {
                    // Nobody waits for it after an error.
                    let _ = result.send(work(job));
                }
            });
        }
        let consumed = (|| {
            for result in &results {
                let result = result.recv();
                consume(result.map_err(|_| anyhow!("a worker thread panicked"))??)?;
            }
            Ok(())
        })();
        // The producer notices this.
        drop(results);
        let produced = producer
            .join()
            .unwrap_or_else(|_| Err(anyhow!("a worker thread panicked")));
        // What stopped the consumer comes first in the data.
        consumed.and(produced)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn results_keep_their_order() -> Result<()> {
        let mut seen = Vec::new();
        run(
            |job| {
                assert!((0..200u64).all(job));
                Ok(())
            },
            || {
                Ok(|n: u64| {
                    thread::sleep(Duration::from_micros(n * 7919 % 300));
                    Ok(n * 2)
                })
            },
            |n| {
                seen.push(n);
                Ok(())
            },
        )?;
        assert!(seen.into_iter().eq((0..200).map(|n| n * 2)));
        Ok(())
    }

    #[test]
    fn errors_end_all_threads() {
        // An endless producer has to notice each of them.
        let run = |produce_fails: bool, work_fails: bool, consume_fails: bool| {
            let mut consumed = 0;
            let result = run(
                |job| {
                    let mut n = 0u64;
                    while job(n) {
                        n += 1;
                        anyhow::ensure!(!produce_fails || n < 50, "produce");
                    }
                    Ok(())
                },
                || {
                    Ok(move |n| {
                        anyhow::ensure!(!work_fails || n != 50, "work");
                        Ok(n)
                    })
                },
                |n| {
                    anyhow::ensure!(!consume_fails || n != 50, "consume");
                    consumed += 1;
                    Ok(())
                },
            );
            (result.unwrap_err().to_string(), consumed)
        };
        assert_eq!(run(true, false, false), ("produce".into(), 50));
        assert_eq!(run(false, true, false), ("work".into(), 50));
        assert_eq!(run(false, false, true), ("consume".into(), 50));
    }
}
