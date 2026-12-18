//! Output progress data using the json-lines format. For more information
//! see <https://jsonlines.org/>.

use anyhow::Result;
use canon_json::CanonJsonSerialize;
use schemars::JsonSchema;
use serde::Serialize;
use std::borrow::Cow;
use std::cell::RefCell;
use std::future::Future;
use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::net::unix::pipe::Sender;
use tokio::sync::{Mutex, Notify, watch};
use tokio::task::JoinHandle;

struct StatusTask {
    stop: Arc<Notify>,
    task: JoinHandle<()>,
}

tokio::task_local! {
    // A command owns at most one progress descriptor.
    static STATUS_TASK: RefCell<Option<StatusTask>>;
}

/// Keep the runtime alive until a ready reader sees the final status, even
/// when the command returned without yielding after publishing it.
pub(crate) async fn with_status_task<T>(command: impl Future<Output = T>) -> T {
    STATUS_TASK
        .scope(RefCell::default(), async {
            let result = command.await;
            finish_status().await;
            result
        })
        .await
}

/// Also used before reboot/exec, which do not return to the command runner.
pub(crate) async fn finish_status() {
    if let Ok(Some(mut worker)) = STATUS_TASK.try_with(RefCell::take) {
        worker.stop.notify_one();
        const DRAIN_TIMEOUT: Duration = Duration::from_millis(100);
        if tokio::time::timeout(DRAIN_TIMEOUT, &mut worker.task)
            .await
            .is_err()
        {
            worker.task.abort();
        }
    }
}

// Maximum number of times per second that an event will be written.
const REFRESH_HZ: u16 = 5;

/// Semantic version of the protocol.
pub(crate) const API_VERSION: &str = "0.2.0";

/// An incremental update to e.g. a container image layer download.
/// The first time a given "subtask" name is seen, a new progress bar should be created.
/// If bytes == bytes_total, then the subtask is considered complete.
#[derive(
    Debug, serde::Serialize, serde::Deserialize, Default, Clone, JsonSchema, PartialEq, Eq,
)]
#[serde(rename_all = "camelCase")]
pub struct SubTaskBytes<'t> {
    /// A machine readable type for the task (used for i18n).
    /// (e.g., "ostree_chunk", "ostree_derived")
    #[serde(borrow)]
    pub subtask: Cow<'t, str>,
    /// A human readable description of the task if i18n is not available.
    /// (e.g., "OSTree Chunk:", "Derived Layer:")
    #[serde(borrow)]
    pub description: Cow<'t, str>,
    /// A human and machine readable identifier for the task
    /// (e.g., ostree chunk/layer hash).
    #[serde(borrow)]
    pub id: Cow<'t, str>,
    /// The number of bytes fetched by a previous run (e.g., zstd_chunked).
    pub bytes_cached: u64,
    /// Updated byte level progress
    pub bytes: u64,
    /// Total number of bytes
    pub bytes_total: u64,
}

/// Marks the beginning and end of a dictrete step
#[derive(
    Debug, serde::Serialize, serde::Deserialize, Default, Clone, JsonSchema, PartialEq, Eq,
)]
#[serde(rename_all = "camelCase")]
pub struct SubTaskStep<'t> {
    /// A machine readable type for the task (used for i18n).
    /// (e.g., "ostree_chunk", "ostree_derived")
    #[serde(borrow)]
    pub subtask: Cow<'t, str>,
    /// A human readable description of the task if i18n is not available.
    /// (e.g., "OSTree Chunk:", "Derived Layer:")
    #[serde(borrow)]
    pub description: Cow<'t, str>,
    /// A human and machine readable identifier for the task
    /// (e.g., ostree chunk/layer hash).
    #[serde(borrow)]
    pub id: Cow<'t, str>,
    /// Starts as false when beginning to execute and turns true when completed.
    pub completed: bool,
}

/// The severity of a `Message` event.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MessageLevel {
    /// Regular status output, e.g. which image was queued for the next boot.
    Info,
    /// Something the user should pay attention to, which did not cause
    /// the operation to fail.
    Warning,
}

/// An event emitted as JSON.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(
    tag = "type",
    rename_all = "PascalCase",
    rename_all_fields = "camelCase"
)]
pub enum Event<'t> {
    Start {
        /// The semantic version of the progress protocol.
        #[serde(borrow)]
        version: Cow<'t, str>,
    },
    /// An incremental update to a container image layer download
    ProgressBytes {
        /// A machine readable type (e.g., pulling) for the task (used for i18n
        /// and UI customization).
        #[serde(borrow)]
        task: Cow<'t, str>,
        /// A human readable description of the task if i18n is not available.
        #[serde(borrow)]
        description: Cow<'t, str>,
        /// A human and machine readable unique identifier for the task
        /// (e.g., the image name). For tasks that only happen once,
        /// it can be set to the same value as task.
        #[serde(borrow)]
        id: Cow<'t, str>,
        /// The number of bytes fetched by a previous run.
        bytes_cached: u64,
        /// The number of bytes already fetched.
        bytes: u64,
        /// Total number of bytes. If zero, then this should be considered "unspecified".
        bytes_total: u64,
        /// The number of steps fetched by a previous run.
        steps_cached: u64,
        /// The initial position of progress.
        steps: u64,
        /// The total number of steps (e.g. container image layers, RPMs)
        steps_total: u64,
        /// The currently running subtasks.
        subtasks: Vec<SubTaskBytes<'t>>,
    },
    /// An incremental update with discrete steps
    ProgressSteps {
        /// A machine readable type (e.g., pulling) for the task (used for i18n
        /// and UI customization).
        #[serde(borrow)]
        task: Cow<'t, str>,
        /// A human readable description of the task if i18n is not available.
        #[serde(borrow)]
        description: Cow<'t, str>,
        /// A human and machine readable unique identifier for the task
        /// (e.g., the image name). For tasks that only happen once,
        /// it can be set to the same value as task.
        #[serde(borrow)]
        id: Cow<'t, str>,
        /// The number of steps fetched by a previous run.
        steps_cached: u64,
        /// The initial position of progress.
        steps: u64,
        /// The total number of steps (e.g. container image layers, RPMs)
        steps_total: u64,
        /// The currently running subtasks.
        subtasks: Vec<SubTaskStep<'t>>,
    },
    /// A human readable status message, with the same text that is
    /// printed to the terminal. The text is not a stable interface.
    Message {
        /// The severity of the message.
        level: MessageLevel,
        /// The message text, without a trailing newline.
        #[serde(borrow)]
        text: Cow<'t, str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawProgressFd(RawFd);

impl FromStr for RawProgressFd {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let fd = s.parse::<u32>()?;
        // Sanity check
        if matches!(fd, 0..=2) {
            anyhow::bail!("Cannot use fd {fd} for progress JSON")
        }
        Ok(Self(fd.try_into()?))
    }
}

#[derive(Debug)]
struct ProgressWriterInner {
    /// true if we sent the initial Start message
    sent_start: bool,
    last_write: Option<std::time::Instant>,
    fd: BufWriter<Sender>,
}

/// Writes progress events as JSON lines to the file descriptor given
/// with `--progress-fd`, if any.
///
/// Async progress producers await their writes. Synchronous status producers
/// replace the pending status without waiting for the pipe.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProgressWriter {
    inner: Arc<Mutex<Option<ProgressWriterInner>>>,
    status: Option<watch::Sender<Option<Event<'static>>>>,
}

impl From<Sender> for ProgressWriter {
    fn from(value: Sender) -> Self {
        let inner = ProgressWriterInner {
            sent_start: false,
            last_write: None,
            fd: BufWriter::new(value),
        };
        let writer = Self {
            inner: Arc::new(Some(inner).into()),
            status: None,
        };
        let (tx, mut rx) = watch::channel(None);
        // The worker must not own a sender: it drains the final status and
        // releases the fd when the command drops its last writer.
        let worker = writer.clone();
        let stop = Arc::new(Notify::new());
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = rx.changed() => if changed.is_err() { break },
                    _ = shutdown.notified() => break,
                }
                let event = rx.borrow_and_update().clone();
                if let Some(event) = event {
                    worker.send(event).await;
                }
            }
        });
        let _ = STATUS_TASK.try_with(|slot| slot.replace(Some(StatusTask { stop, task })));
        Self {
            status: Some(tx),
            ..writer
        }
    }
}

impl TryFrom<OwnedFd> for ProgressWriter {
    type Error = anyhow::Error;

    fn try_from(value: OwnedFd) -> Result<Self> {
        Ok(Sender::from_owned_fd(value)?.into())
    }
}

impl TryFrom<RawProgressFd> for ProgressWriter {
    type Error = anyhow::Error;

    #[allow(unsafe_code)]
    fn try_from(fd: RawProgressFd) -> Result<Self> {
        unsafe { OwnedFd::from_raw_fd(fd.0) }.try_into()
    }
}

impl ProgressWriter {
    /// Serialize the target value as a single line of JSON and write it.
    async fn send_impl_inner<T: Serialize>(inner: &mut ProgressWriterInner, v: T) -> Result<()> {
        // canon_json is guaranteed not to output newlines here
        let buf = v.to_canon_json_vec()?;
        inner.fd.write_all(&buf).await?;
        // We always end in a newline
        inner.fd.write_all(b"\n").await?;
        // And flush to ensure the remote side sees updates immediately
        inner.fd.flush().await?;
        Ok(())
    }

    /// Serialize the target object to JSON as a single line
    async fn send_impl<T: Serialize>(&self, v: T, required: bool) -> Result<()> {
        let mut guard = self.inner.lock().await;
        // Check if we have an inner value; if not, nothing to do.
        let Some(inner) = guard.as_mut() else {
            return Ok(());
        };

        // If this is our first message, emit the Start message
        if !inner.sent_start {
            inner.sent_start = true;
            let start = Event::Start {
                version: API_VERSION.into(),
            };
            Self::send_impl_inner(inner, &start).await?;
        }

        // For messages that can be dropped, if we already sent an update within this cycle, discard this one.
        // TODO: Also consider querying the pipe buffer and also dropping if we can't do this write.
        let now = Instant::now();
        if !required {
            const REFRESH_MS: u32 = 1000 / REFRESH_HZ as u32;
            if let Some(elapsed) = inner.last_write.map(|w| now.duration_since(w)) {
                if elapsed.as_millis() < REFRESH_MS.into() {
                    return Ok(());
                }
            }
        }

        Self::send_impl_inner(inner, &v).await?;
        // Update the last write time
        inner.last_write = Some(now);
        Ok(())
    }

    /// Send an event.
    pub(crate) async fn send(&self, event: Event<'_>) {
        self.send_or_disable(event, true).await
    }

    /// Send an event that can be dropped.
    pub(crate) async fn send_lossy(&self, event: Event<'_>) {
        self.send_or_disable(event, false).await
    }

    /// Print a status message for the user, and if a progress fd is
    /// attached, also send it there as an [`Event::Message`].
    ///
    /// Like `println!()` and `eprintln!()`, info messages go to stdout
    /// and warnings to stderr; unlike them, a failure to write (e.g. a
    /// closed pipe) is ignored rather than causing a panic.
    pub(crate) fn message(&self, level: MessageLevel, text: impl AsRef<str>) {
        let text = text.as_ref();
        let _ = match level {
            MessageLevel::Info => writeln!(std::io::stdout().lock(), "{text}"),
            MessageLevel::Warning => writeln!(std::io::stderr().lock(), "{text}"),
        };
        self.send_status(level, text);
    }

    pub(crate) fn send_status(&self, level: MessageLevel, text: &str) {
        if let Some(status) = &self.status {
            status.send_replace(Some(Event::Message {
                level,
                text: text.to_owned().into(),
            }));
        }
    }

    /// Shorthand for [`Self::message`] with [`MessageLevel::Info`].
    pub(crate) fn info(&self, text: impl AsRef<str>) {
        self.message(MessageLevel::Info, text)
    }

    /// Shorthand for [`Self::message`] with [`MessageLevel::Warning`].
    pub(crate) fn warning(&self, text: impl AsRef<str>) {
        self.message(MessageLevel::Warning, text)
    }

    #[expect(
        clippy::print_stderr,
        reason = "the progress fd itself is failing, so report it on stderr"
    )]
    async fn send_or_disable(&self, event: Event<'_>, required: bool) {
        if let Err(e) = self.send_impl(event, required).await {
            eprintln!("Failed to write to jsonl: {e}");
            // Stop writing to fd but let process continue
            let _ = self.inner.lock().await.take();
        }
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::net::unix::pipe::{Receiver, pipe};
    use tokio::time::timeout;

    use super::*;

    #[test]
    fn status_only_command_exits() -> Result<()> {
        use std::io::Read;

        let (mut reader, pipe) = std::io::pipe()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(with_status_task(async {
                let writer = ProgressWriter::try_from(OwnedFd::from(pipe))?;
                writer.info("unchanged");
                anyhow::Ok(())
            }))?;
        let mut output = String::new();
        reader.read_to_string(&mut output)?;
        let events = output
            .lines()
            .map(serde_json::from_str::<Event>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            events,
            [
                Event::Start {
                    version: API_VERSION.into()
                },
                Event::Message {
                    level: MessageLevel::Info,
                    text: "unchanged".into()
                }
            ]
        );
        Ok(())
    }

    fn full_pipe() -> Result<(ProgressWriter, Receiver, usize)> {
        let (send, recv) = pipe()?;
        let mut filled = 0;
        loop {
            match rustix::io::write(&send, &[0; 4096]) {
                Ok(n) => filled += n,
                Err(rustix::io::Errno::AGAIN) => break,
                Err(err) => return Err(err.into()),
            }
        }
        Ok((send.into(), recv, filled))
    }

    #[tokio::test]
    async fn status_does_not_wait_for_reader() -> Result<()> {
        let _unread = timeout(
            Duration::from_secs(5),
            with_status_task(async {
                let (writer, unread, _) = full_pipe()?;
                let (done, completed) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    for i in 0..1000 {
                        writer.send_status(MessageLevel::Info, &i.to_string());
                    }
                    let _ = done.send(());
                });
                timeout(Duration::from_secs(5), completed).await??;
                anyhow::Ok(unread)
            }),
        )
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn slow_reader_gets_latest_status() -> Result<()> {
        let (writer, mut recv, filled) = full_pipe()?;
        writer.send_status(MessageLevel::Info, "first");
        tokio::task::yield_now().await;
        for _ in 0..1000 {
            writer.send_status(MessageLevel::Info, "stale");
        }
        writer.send_status(MessageLevel::Warning, "latest");
        drop(writer);

        timeout(Duration::from_secs(5), async {
            recv.read_exact(&mut vec![0; filled]).await?;
            let mut lines = BufReader::new(recv).lines();
            let start = lines.next_line().await?.unwrap();
            assert!(matches!(serde_json::from_str(&start)?, Event::Start { .. }));
            // At most one write was in flight before we resumed draining.
            let mut line = lines.next_line().await?.unwrap();
            if matches!(serde_json::from_str(&line)?, Event::Message { text, .. } if text == "first") {
                line = lines.next_line().await?.unwrap();
            }
            assert_eq!(serde_json::from_str::<Event>(&line)?, Event::Message { level: MessageLevel::Warning, text: "latest".into() });
            assert!(lines.next_line().await?.is_none());
            anyhow::Ok(())
        }).await??;
        Ok(())
    }

    #[tokio::test]
    async fn test_jsonl() -> Result<()> {
        let testvalues = [
            Event::ProgressSteps {
                task: "sometask".into(),
                description: "somedesc".into(),
                id: "someid".into(),
                steps_cached: 0,
                steps: 0,
                steps_total: 3,
                subtasks: Vec::new(),
            },
            Event::ProgressBytes {
                task: "sometask".into(),
                description: "somedesc".into(),
                id: "someid".into(),
                bytes_cached: 0,
                bytes: 11,
                bytes_total: 42,
                steps_cached: 0,
                steps: 0,
                steps_total: 3,
                subtasks: Vec::new(),
            },
            Event::Message {
                level: MessageLevel::Warning,
                text: "some warning".into(),
            },
        ];
        let (send, recv) = tokio::net::unix::pipe::pipe()?;
        let testvalues_sender = testvalues.iter().cloned();
        let sender = async move {
            let w = ProgressWriter::from(send);
            for value in testvalues_sender {
                match value {
                    // Exercise the helper, which should send the same event
                    Event::Message { level, text } => w.message(level, text),
                    value => w.send(value).await,
                }
            }
            anyhow::Ok(())
        };
        let testvalues = &testvalues;
        let receiver = async move {
            let tf = BufReader::new(recv);
            let mut expected = testvalues.iter();
            let mut lines = tf.lines();
            let mut got_first = false;
            while let Some(line) = lines.next_line().await? {
                let found: Event = serde_json::from_str(&line)?;
                let expected_value = if !got_first {
                    got_first = true;
                    &Event::Start {
                        version: API_VERSION.into(),
                    }
                } else {
                    expected.next().unwrap()
                };
                assert_eq!(&found, expected_value);
            }
            assert!(got_first && expected.next().is_none());
            anyhow::Ok(())
        };
        tokio::try_join!(sender, receiver)?;
        Ok(())
    }
}
