use fibre::mpmc::{self, AsyncReceiver, AsyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Sync worker threads fed from async code over fibre channels.
///
/// Each job runs whole on one worker, so a file costs one hop between the async side and
/// the threads rather than one per call.
pub struct Pool<J: Send + 'static, R: Send + 'static> {
  jobs: Option<AsyncSender<J>>,
  results: AsyncReceiver<R>,
  workers: Vec<JoinHandle<()>>,
}

impl<J: Send + 'static, R: Send + 'static> Pool<J, R> {
  pub fn new<F>(threads: usize, capacity: usize, work: F) -> Self
  where
    F: Fn(J) -> R + Send + Sync + 'static,
  {
    let (jobs, job_rx) = mpmc::bounded_async::<J>(capacity);
    let (result_tx, results) = mpmc::bounded_async::<R>(capacity);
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
            if result_tx.send(work(job)).is_err() {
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

  /// Runs every job and returns the results in completion order.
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
        Ok(result) => out.push(result),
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
