//! The standard streams of a container across its runs: where its output goes (the log, attached
//! clients) and where attached clients' input goes (the running process's stdin).
//!
//! While the container runs, one task (the pump) reads its output from the runtime, writes it to
//! the log and hands it to every attached client, waiting for slow clients as Moby does (a client
//! that does not read holds up the container's output). Clients may attach before the container
//! starts (`docker run`, `docker start -a`): they get the output of the next run. When the output
//! ends, the pump flushes the log, ends every attachment and reports that it is drained; the exit
//! monitor waits for that, so a container is only reported as exited once its output is logged.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use hyper::body::Bytes;
use tokio::sync::{mpsc, oneshot, watch};

use super::logs::{Attributes, LogConfig, LogWriter};
use super::runtime::{Output, ProcessIo};

/// Output buffered per attached client before the pump waits for it.
const ATTACH_BUFFER: usize = 64;

/// What `--follow` readers watch: every change means "read again".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogState {
    /// A run's output is being logged.
    pub open: bool,
    /// Messages logged so far (changes on every write).
    pub written: u64,
    /// Rotations of the log file so far.
    pub rotations: u64,
}

/// A container's streams.
#[derive(Debug)]
pub struct Streams {
    /// `None` for the `none` driver.
    log: Option<(std::path::PathBuf, LogConfig)>,
    /// Written with every log entry (`--log-opt labels=…,env=…`).
    attrs: Attributes,
    log_state: watch::Sender<LogState>,
    attached: Mutex<Vec<mpsc::Sender<Output>>>,
    /// The running process's stdin, while it runs with one and it is open.
    stdin: watch::Sender<Option<mpsc::Sender<Bytes>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Streams {
    /// Streams logging to `log` (path and config), or nowhere.
    #[must_use]
    pub fn new(log: Option<(std::path::PathBuf, LogConfig)>, attrs: Attributes) -> Arc<Self> {
        Arc::new(Self {
            log,
            attrs,
            log_state: watch::Sender::new(LogState::default()),
            attached: Mutex::new(Vec::new()),
            stdin: watch::Sender::new(None),
        })
    }

    /// Output of the current run (or of the next one, if none is running) until it ends.
    pub fn attach(&self) -> mpsc::Receiver<Output> {
        let (sender, receiver) = mpsc::channel(ATTACH_BUFFER);
        lock(&self.attached).push(sender);
        receiver
    }

    /// The running process's stdin, `None` while there is none.
    pub fn stdin(&self) -> watch::Receiver<Option<mpsc::Sender<Bytes>>> {
        self.stdin.subscribe()
    }

    /// Closes the running process's stdin (`StdinOnce`).
    pub fn close_stdin(&self) {
        self.stdin.send_replace(None);
    }

    /// Ends every attachment waiting for a run that failed to start, as Moby resets a
    /// container's streams then. Only while no run is connected.
    pub fn abort(&self) {
        self.stdin.send_replace(None);
        lock(&self.attached).clear();
    }

    /// For `--follow`: changes whenever something was logged or the run ended.
    pub fn log_state(&self) -> watch::Receiver<LogState> {
        self.log_state.subscribe()
    }

    /// How many log readers are subscribed (tests: a reader that ended unsubscribed).
    #[cfg(test)]
    pub(crate) fn log_readers(&self) -> usize {
        self.log_state.receiver_count()
    }

    /// Connects a new run's streams. The returned receiver completes once its output has ended
    /// and is logged.
    pub fn begin(self: &Arc<Self>, io: ProcessIo) -> oneshot::Receiver<()> {
        let ProcessIo { stdin, output } = io;
        self.stdin.send_replace(stdin);
        let writer = self.log.as_ref().and_then(|(path, config)| {
            LogWriter::open(path.clone(), *config)
                .map(|writer| writer.with_attrs(self.attrs.clone()))
                .inspect_err(|error| {
                    tracing::warn!(path = %path.display(), %error, "cannot open the log file");
                })
                .ok()
        });
        self.log_state.send_modify(|state| state.open = true);
        let (drained, done) = oneshot::channel();
        tokio::spawn(Arc::clone(self).pump(output, writer, drained));
        done
    }

    async fn pump(
        self: Arc<Self>,
        mut output: mpsc::Receiver<Output>,
        mut writer: Option<LogWriter>,
        drained: oneshot::Sender<()>,
    ) {
        while let Some(chunk) = output.recv().await {
            if let Some(log) = &mut writer {
                match log.write(&chunk, SystemTime::now()) {
                    Ok(rotated) => self.logged(rotated),
                    Err(error) => {
                        tracing::warn!(%error, "cannot write the container's log; stops logging");
                        writer = None;
                    }
                }
            }
            let attached = lock(&self.attached).clone();
            let mut gone = false;
            for client in &attached {
                gone |= client.send(chunk.clone()).await.is_err();
            }
            if gone {
                lock(&self.attached).retain(|client| !client.is_closed());
            }
        }
        if let Some(log) = &mut writer {
            match log.finish(SystemTime::now()) {
                Ok(rotated) => self.logged(rotated),
                Err(error) => tracing::warn!(%error, "cannot write the container's log"),
            }
        }
        drop(writer);
        self.stdin.send_replace(None);
        lock(&self.attached).clear();
        self.log_state.send_modify(|state| state.open = false);
        let _ = drained.send(());
    }

    fn logged(&self, rotated: bool) {
        self.log_state.send_modify(|state| {
            state.written += 1;
            state.rotations += u64::from(rotated);
        });
    }
}
