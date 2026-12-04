use anyhow::{Context, Result, anyhow};
use smol::channel::{self, Receiver, Sender};
use std::{
    io,
    sync::{Arc, Mutex},
    thread,
};

#[derive(Clone)]
pub struct Cancellation {
    signal: Sender<()>,
    cancelled: Receiver<()>,
}

impl Cancellation {
    pub fn new() -> Self {
        let (signal, cancelled) = channel::bounded(1);
        Self { signal, cancelled }
    }

    pub fn cancel(&self) {
        self.signal.close();
    }

    pub fn is_cancelled(&self) -> bool {
        self.signal.is_closed()
    }

    pub async fn cancelled(&self) {
        let _ = self.cancelled.recv().await;
    }
}

pub struct LoadResult<T> {
    pub ticket: u64,
    pub result: Result<T>,
    pub complete: bool,
}

pub struct Loader<Q, T> {
    wake: io::Result<Sender<()>>,
    results: Receiver<LoadResult<T>>,
    latest: Arc<Mutex<Latest<Q>>>,
    ticket: u64,
}

struct Latest<Q> {
    pending: Option<Request<Q>>,
    cancel: Option<Cancellation>,
    wake_pending: bool,
}

struct Request<Q> {
    query: Q,
    ticket: u64,
    cancel: Cancellation,
}

impl<Q: Send + 'static, T: Send + 'static> Loader<Q, T> {
    pub fn start(
        name: &str,
        search: impl Fn(Q, Cancellation) -> Result<T> + Send + 'static,
    ) -> Self {
        Self::stream(name, move |query, cancel, _| search(query, cancel))
    }

    pub fn stream(
        name: &str,
        search: impl Fn(Q, Cancellation, &mut dyn FnMut(T)) -> Result<T> + Send + 'static,
    ) -> Self {
        let (wake, wakes) = channel::unbounded();
        let (completed, results) = channel::unbounded();
        let latest = Arc::new(Mutex::new(Latest {
            pending: None,
            cancel: None,
            wake_pending: false,
        }));
        let worker_latest = latest.clone();
        let wake = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while wakes.recv_blocking().is_ok() {
                    let job = {
                        let mut latest = worker_latest.lock().expect("mailbox lookup state");
                        latest.wake_pending = false;
                        latest.pending.take()
                    };
                    let Some(job) = job else {
                        continue;
                    };
                    if job.cancel.is_cancelled() {
                        continue;
                    }
                    let publish = |result, complete| {
                        let _latest = worker_latest.lock().expect("mailbox lookup state");
                        job.cancel.is_cancelled()
                            || completed
                                .try_send(LoadResult {
                                    ticket: job.ticket,
                                    result,
                                    complete,
                                })
                                .is_ok()
                    };
                    let result = search(job.query, job.cancel.clone(), &mut |chunk| {
                        publish(Ok(chunk), false);
                    });
                    if !publish(result, true) {
                        break;
                    }
                }
            })
            .map(|_| wake);
        Self {
            wake,
            results,
            latest,
            ticket: 0,
        }
    }

    pub fn request(&mut self, query: Q) -> Result<u64> {
        let wake = self
            .wake
            .as_ref()
            .map_err(|error| anyhow!("start mailbox lookup worker: {error}"))?;
        let ticket = self
            .ticket
            .checked_add(1)
            .context("mailbox lookup ticket exhausted")?;
        let mut latest = self.latest.lock().expect("mailbox lookup state");
        if wake.is_closed() {
            return Err(anyhow!("mailbox lookup worker stopped"));
        }

        latest.cancel();
        let cancel = Cancellation::new();
        latest.cancel = Some(cancel.clone());
        latest.pending = Some(Request {
            query,
            ticket,
            cancel,
        });

        if !latest.wake_pending {
            if wake.try_send(()).is_err() {
                latest.cancel();
                return Err(anyhow!("mailbox lookup worker stopped"));
            }
            latest.wake_pending = true;
        }
        self.ticket = ticket;
        Ok(ticket)
    }

    pub fn results(&self) -> Receiver<LoadResult<T>> {
        self.results.clone()
    }

    pub fn cancel(&mut self) {
        self.latest.lock().expect("mailbox lookup state").cancel();
    }
}

impl<Q> Latest<Q> {
    fn cancel(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.pending = None;
    }
}

impl<Q, T> Drop for Loader<Q, T> {
    fn drop(&mut self) {
        self.latest.lock().expect("mailbox lookup state").cancel();
        if let Ok(wake) = &self.wake {
            wake.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    const TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn cancellation_reaches_existing_and_late_waiters() {
        let cancellation = Cancellation::new();
        smol::block_on(async {
            let mut waiting = std::pin::pin!(cancellation.cancelled());
            assert_eq!(smol::future::poll_once(waiting.as_mut()).await, None);
            cancellation.cancel();
            assert_eq!(smol::future::poll_once(waiting).await, Some(()));
            assert_eq!(
                smol::future::poll_once(cancellation.cancelled()).await,
                Some(())
            );
        });
    }

    fn result<T>(receiver: &Receiver<LoadResult<T>>) -> LoadResult<T> {
        smol::block_on(smol::future::race(
            async {
                receiver
                    .recv()
                    .await
                    .expect("mailbox lookup result channel")
            },
            async {
                smol::Timer::after(TIMEOUT).await;
                panic!("timed out waiting for mailbox lookup");
            },
        ))
    }

    #[test]
    fn cancels_the_running_search_and_coalesces_pending_searches() -> Result<()> {
        let (started, calls) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel();
        let mut loader = Loader::start("test-load", move |query: String, cancelled| {
            started.send(query.to_owned())?;
            if query == "first" {
                blocked.recv_timeout(TIMEOUT)?;
                assert!(cancelled.is_cancelled());
            }
            Ok(())
        });
        let receiver = loader.results();
        let first = loader.request("first".into())?;
        assert_eq!(calls.recv_timeout(TIMEOUT)?, "first");
        let superseded = loader.request("superseded".into())?;
        let latest = loader.request("latest".into())?;
        assert!(first < superseded && superseded < latest);
        unblock.send(())?;
        assert_eq!(calls.recv_timeout(TIMEOUT)?, "latest");
        let completed = result(&receiver);
        assert_eq!(completed.ticket, latest);
        assert!(completed.complete);
        completed.result?;
        assert!(receiver.is_empty());
        Ok(())
    }

    #[test]
    fn cancel_removes_the_pending_work_and_drop_releases_the_worker() -> Result<()> {
        let (started, calls) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel();
        let (finished, outcome) = mpsc::channel();
        let mut loader = Loader::start("test-load", move |query: String, cancelled| {
            started.send(query.to_owned())?;
            blocked.recv_timeout(TIMEOUT)?;
            finished.send(cancelled.is_cancelled())?;
            Ok(())
        });
        let receiver = loader.results();
        loader.request("first".into())?;
        assert_eq!(calls.recv_timeout(TIMEOUT)?, "first");
        loader.request("pending".into())?;
        loader.cancel();
        drop(loader);
        unblock.send(())?;
        assert!(outcome.recv_timeout(TIMEOUT)?);
        assert!(matches!(
            smol::block_on(smol::future::race(async { receiver.recv().await }, async {
                smol::Timer::after(TIMEOUT).await;
                panic!("mailbox lookup worker did not exit");
            })),
            Err(channel::RecvError)
        ));
        assert!(calls.try_recv().is_err());
        Ok(())
    }
}
