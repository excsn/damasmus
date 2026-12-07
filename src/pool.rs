use fibre::mpmc::{self, AsyncReceiver, AsyncSender};
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Sync worker threads fed from async code over fibre channels.
///
/// Each job runs whole on one worker, so a file costs one hop between the async side and
/// the threads rather than one per call.
pub struct Pool<J: Send + 'static, R: Send + 'static> {
  jobs: Option<AsyncSender<J>>,
  /// A job's result. An error holds what the job panicked with.
  results: AsyncReceiver<thread::Result<R>>,
  workers: Vec<JoinHandle<()>>,
}

impl<J: Send + 'static, R: Send + 'static> Pool<J, R> {
  pub fn new<F>(threads: usize, capacity: usize, work: F) -> Self
  where
    F: Fn(J) -> R + Send + Sync + 'static,
  {
    let (jobs, job_rx) = mpmc::bounded_async::<J>(capacity);
    let (result_tx, results) = mpmc::bounded_async::<thread::Result<R>>(capacity);
    let job_rx = job_rx.to_sync();
    let result_tx = result_tx.to_sync();
    let work = Arc::new(work);

    let workers = (0..threads.max(1))
      .map(|_| {
        let job_rx = job_rx.clone();
        let result_tx = result_tx.clone();
        let work = Arc::clone(&work);
        thread::spawn(move || {
          while let Ok(job) = job_rx.recv() {
            let result = panic::catch_unwind(AssertUnwindSafe(|| work(job)));
            if result_tx.send(result).is_err() {
              break;
            }
          }
        })
      })
      .collect();

    Self {
      jobs: Some(jobs),
      results,
      workers,
    }
  }

  /// A handle for submitting jobs. Submit from a task other than the one reading results,
  /// since both channels are bounded.
  pub fn submitter(&self) -> AsyncSender<J> {
    self.jobs.as_ref().expect("pool is still open").clone()
  }

  /// Runs every job and returns the results in completion order. Panics with a job's own
  /// panic when one panics.
  pub async fn run_all(&mut self, jobs: Vec<J>) -> Vec<R> {
    let count = jobs.len();
    let submitter = self.submitter();
    let feeder = tokio::spawn(async move {
      for job in jobs {
        if submitter.send(job).await.is_err() {
          break;
        }
      }
    });

    let mut out = Vec::with_capacity(count);
    while out.len() < count {
      match self.results.recv().await {
        Ok(Ok(result)) => out.push(result),
        Ok(Err(panicked)) => panic::resume_unwind(panicked),
        Err(_) => break,
      }
    }
    let _ = feeder.await;
    out
  }

  /// Closes the job channel and waits for the workers to exit.
  pub fn shutdown(mut self) {
    self.jobs = None;
    for worker in self.workers.drain(..) {
      let _ = worker.join();
    }
  }
}

/// Sync worker threads that answer one job at a time for many async callers, each reply on
/// its own fibre oneshot.
pub struct Service<J: Send + 'static, R: Send + 'static> {
  jobs: AsyncSender<(J, fibre::oneshot::Sender<R>)>,
}

impl<J: Send + 'static, R: Send + 'static> Clone for Service<J, R> {
  fn clone(&self) -> Self {
    Self {
      jobs: self.jobs.clone(),
    }
  }
}

impl<J: Send + 'static, R: Send + 'static> Service<J, R> {
  pub fn new<F>(threads: usize, capacity: usize, work: F) -> Self
  where
    F: Fn(J) -> R + Send + Sync + 'static,
  {
    let (jobs, job_rx) = mpmc::bounded_async::<(J, fibre::oneshot::Sender<R>)>(capacity);
    let job_rx = job_rx.to_sync();
    let work = Arc::new(work);
    for _ in 0..threads.max(1) {
      let job_rx = job_rx.clone();
      let work = Arc::clone(&work);
      thread::spawn(move || {
        while let Ok((job, reply)) = job_rx.recv() {
          let _ = reply.send(work(job));
        }
      });
    }
    Self { jobs }
  }

  /// Runs `job` on a worker. `None` when the workers are gone.
  pub async fn call(&self, job: J) -> Option<R> {
    let (reply, mut answer) = fibre::oneshot::oneshot();
    self.jobs.send((job, reply)).await.ok()?;
    answer.recv().await.ok()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  #[tokio::test(flavor = "multi_thread")]
  async fn run_all_returns_one_result_per_job() {
    let mut pool = Pool::new(3, 4, |n: u32| n * 2);
    let mut doubled = pool.run_all((0..50).collect()).await;
    doubled.sort();
    assert_eq!(doubled, (0..50).map(|n| n * 2).collect::<Vec<_>>());
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_job_that_panics_panics_the_caller_of_run_all() {
    let run = tokio::spawn(async {
      let mut pool = Pool::new(2, 8, |n: u32| {
        if n == 3 {
          panic!("job {n} failed");
        }
        n
      });
      pool.run_all((0..8).collect()).await
    });
    let joined = tokio::time::timeout(Duration::from_secs(5), run).await.expect("run_all came back");
    assert!(joined.is_err_and(|e| e.is_panic()));
  }
}
