//! Threads that each run their own single-threaded runtime.
//!
//! A QUIC connection has one task that drives the protocol and one or more for
//! every stream. They share the state of the connection and wake each other for
//! nearly every batch of packets. On a runtime with several threads that means
//! waiting for a lock and waking another thread through the kernel, which cost
//! more than the encryption. On one thread neither happens, so a connection
//! stays on the thread that accepted it, together with everything it relays.

use std::future::Future;
use std::io;

use tokio::runtime::{Builder, Handle};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Tasks that run between two looks at the sockets and timers. The default of
/// tokio is 61. A task here can keep the thread busy for tens of microseconds,
/// and acknowledgements and small requests would then wait for milliseconds.
const EVENT_INTERVAL: u32 = 8;

/// A thread that runs the tasks it is given until it is dropped.
pub struct Worker {
    handle: Handle,
    stop: CancellationToken,
}

impl Worker {
    pub fn spawn(name: &str) -> io::Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .event_interval(EVENT_INTERVAL)
            .build()?;
        let handle = runtime.handle().clone();
        let stop = CancellationToken::new();

        let stopped = stop.clone();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                runtime.block_on(stopped.cancelled());
                runtime.shutdown_background();
            })?;

        Ok(Self { handle, stop })
    }

    /// Runs a task on this thread.
    pub fn spawn_task<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future)
    }

    /// Runs a future on this thread and waits for its result.
    pub async fn run<F>(&self, future: F) -> io::Result<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future).await.map_err(io::Error::other)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The thread is not joined, as this may run on a runtime that must not
        // block. It drops the remaining tasks and ends by itself.
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    #[tokio::test]
    async fn tasks_share_one_thread() {
        let worker = Worker::spawn("test-worker").unwrap();
        let (outer, inner) = worker
            .run(async {
                let inner = tokio::spawn(async { std::thread::current().id() });
                (std::thread::current().id(), inner.await.unwrap())
            })
            .await
            .unwrap();
        assert_eq!(outer, inner);
        assert_ne!(outer, std::thread::current().id());
    }

    #[tokio::test]
    async fn dropping_a_worker_ends_its_tasks() {
        let worker = Worker::spawn("test-worker").unwrap();
        let task = worker.spawn_task(std::future::pending::<()>());
        drop(worker);
        let result = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(
            result
                .expect("the task goes on")
                .unwrap_err()
                .is_cancelled()
        );
    }
}
