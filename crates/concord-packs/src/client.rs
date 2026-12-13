use crate::adapter::not_installed;
use crate::cache::Cache;
use crate::protocol::{
    FrameError, MAX_FRAME_BYTES, PROTOCOL_VERSION, Ready, Response, encode_frame, read_frame_bytes,
};
use anyhow::{Context, Result, anyhow, bail};
use concord_core::LanguagePin;
use concord_graph::FileFacts;
use serde::Serialize;
use std::fmt::{self, Display};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread;
use std::time::Duration;

/// How long a worker may take. Both are wall-clock limits enforced from
/// outside the worker, because a grammar's scanner cannot be interrupted
/// from inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// From starting the process to its ready frame: loading and compiling
    /// the grammar.
    pub startup: Duration,
    /// From sending one file to receiving its answer.
    pub per_file: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            startup: Duration::from_secs(60),
            per_file: Duration::from_secs(10),
        }
    }
}

/// `^[a-z0-9][a-z0-9_-]{0,31}$`, the rule of a pinned language name. The
/// worker hands the name to the grammar loader as a C string, so nothing
/// else may reach its command line.
fn valid_name(name: &str) -> bool {
    let tail = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    match name.as_bytes() {
        [first, rest @ ..] => {
            (first.is_ascii_lowercase() || first.is_ascii_digit())
                && rest.len() <= 31
                && rest.iter().copied().all(tail)
        }
        [] => false,
    }
}

/// The request as it goes on the wire, without copying the text. Same shape
/// as [`crate::Request`].
#[derive(Serialize)]
struct RequestRef<'a> {
    text: &'a str,
}

type Frame = Result<Vec<u8>, FrameError>;

/// Why one file could not be extracted while the pack itself is sound. The
/// same file fails the same way again, so a caller may record the file as
/// having no facts instead of failing every operation on it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileFailure {
    /// The worker answered with an error: the parser failed, or the file is
    /// over the extractor's size cap.
    Refused(String),
    /// The worker did not answer within the per-file limit.
    Timeout(Duration),
    /// The worker exited, or its output ended, while it worked on this
    /// file: a grammar that crashes on one input. A worker that never
    /// became ready is a broken pack instead.
    Crashed,
    /// The file does not fit in a request frame: it has this many bytes
    /// once encoded.
    RequestTooLarge(usize),
    /// The worker's answer announced a frame of this many bytes, over the
    /// frame limit.
    AnswerTooLarge(usize),
}

impl Display for FileFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileFailure::Refused(message) => f.write_str(message),
            FileFailure::Timeout(limit) => write!(
                f,
                "the worker did not answer within {limit:?} and was stopped"
            ),
            FileFailure::Crashed => f.write_str("the worker exited while it read this file"),
            FileFailure::RequestTooLarge(len) => write!(
                f,
                "the file needs a frame of {len} bytes, over the limit of {MAX_FRAME_BYTES} bytes"
            ),
            FileFailure::AnswerTooLarge(len) => write!(
                f,
                "the worker's answer of {len} bytes exceeds the limit of {MAX_FRAME_BYTES} bytes"
            ),
        }
    }
}

/// An extraction that did not produce facts.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExtractError {
    /// This file could not be extracted; other files still can.
    File {
        /// The pack that was asked.
        pack: String,
        /// What went wrong with this file.
        failure: FileFailure,
    },
    /// The pack cannot run at all: its worker cannot be started or become
    /// ready, its files are missing or changed, it speaks another protocol,
    /// or it broke the protocol. Callers must fail closed.
    Pack(anyhow::Error),
}

impl Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractError::File { pack, failure } => {
                write!(f, "language pack `{pack}`: {failure}")
            }
            ExtractError::Pack(e) if f.alternate() => write!(f, "{e:#}"),
            ExtractError::Pack(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ExtractError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExtractError::File { .. } => None,
            // `Display` already shows the outermost message.
            ExtractError::Pack(e) => e.source(),
        }
    }
}

/// A running worker. Dropping it kills and reaps the process; the two
/// threads then end on their own, because the pipes they hold are closed.
#[derive(Debug)]
struct Worker {
    child: Child,
    requests: SyncSender<Vec<u8>>,
    frames: Receiver<Frame>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The hashes a pack's files must still have each time a worker starts.
#[derive(Debug)]
struct Pinned {
    cache: Cache,
    grammar_sha256: String,
    tags_sha256: String,
}

/// Extracts files of one pack through a worker process:
/// `<worker exe> pack-worker --name <name> --grammar <path> --tags <path>`,
/// plus `--grammar-sha256 <hex> --tags-sha256 <hex>` for a pinned pack, so
/// that the worker verifies the very bytes it loads.
///
/// The worker starts on the first file. Whenever it is too slow, exits,
/// writes something that is not the protocol or reports an error, it is
/// killed and the call fails; the next call starts a new one. The worker's
/// stdin and stdout are pipes owned by this client, so it never sees the
/// stdout of the calling process; its stderr is the caller's.
#[derive(Debug)]
pub struct Client {
    worker_exe: PathBuf,
    name: String,
    grammar: PathBuf,
    tags: PathBuf,
    timeouts: Timeouts,
    pinned: Option<Pinned>,
    worker: Option<Worker>,
}

impl Client {
    /// A client for the pack `name` whose files are at `grammar` and `tags`.
    /// Nothing is started yet. No hashes are passed to the worker, so this
    /// only suits a worker that does not require them (`concord pack-worker`
    /// does: use [`Client::for_pin`] for it).
    ///
    /// `worker_exe` must be a real executable. On Windows a `.cmd`, `.bat`
    /// or `.ps1` shim cannot be started as a process: pass the program the
    /// shim would run (usually `std::env::current_exe()`).
    pub fn new(
        worker_exe: impl Into<PathBuf>,
        name: &str,
        grammar: impl Into<PathBuf>,
        tags: impl Into<PathBuf>,
        timeouts: Timeouts,
    ) -> Result<Client> {
        if !valid_name(name) {
            bail!(
                "a language pack name is 1 to 32 characters of a-z, 0-9, `_` and `-`, \
                 starting with a letter or digit"
            );
        }
        Ok(Client {
            worker_exe: worker_exe.into(),
            name: name.to_owned(),
            grammar: grammar.into(),
            tags: tags.into(),
            timeouts,
            pinned: None,
            worker: None,
        })
    }

    /// A client for a pinned pack whose files live in `cache`. Each time a
    /// worker starts, both files are checked against the pinned hashes
    /// first, so a file changed after installation is never parsed.
    ///
    /// `worker_exe` must be a real executable, as for [`Client::new`].
    pub fn for_pin(
        worker_exe: impl Into<PathBuf>,
        name: &str,
        pin: &LanguagePin,
        cache: &Cache,
        timeouts: Timeouts,
    ) -> Result<Client> {
        let grammar = cache.path(&pin.grammar_sha256)?;
        let tags = cache.path(&pin.tags_sha256)?;
        let mut client = Client::new(worker_exe, name, grammar, tags, timeouts)?;
        client.pinned = Some(Pinned {
            cache: cache.clone(),
            grammar_sha256: pin.grammar_sha256.clone(),
            tags_sha256: pin.tags_sha256.clone(),
        });
        Ok(client)
    }

    /// The pack this client extracts for.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The worker executable.
    pub fn worker_exe(&self) -> &Path {
        &self.worker_exe
    }

    /// Whether a worker process is currently alive under this client.
    pub fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    /// Kills and reaps the worker, if any. The next file starts a new one.
    pub fn stop(&mut self) {
        self.worker = None;
    }

    /// Facts of one file's text. Blocks for at most the per-file timeout,
    /// plus the startup timeout when a worker has to be started.
    ///
    /// A failure that belongs to this file is [`ExtractError::File`]; any
    /// other is [`ExtractError::Pack`]. Either way a worker that took part is
    /// killed, and the next call starts a new one.
    pub fn extract(&mut self, text: &str) -> Result<FileFacts, ExtractError> {
        let request = match encode_frame(&RequestRef { text }) {
            Ok(request) => request,
            Err(FrameError::TooLarge(len)) => {
                return Err(self.file_failure(FileFailure::RequestTooLarge(len)));
            }
            Err(e) => return Err(ExtractError::Pack(self.error(e))),
        };
        // A worker that wrote or exited while idle is out of step with the
        // one-answer-per-request protocol: its next frame would be read as
        // the answer to this file.
        let out_of_step = self
            .worker
            .as_ref()
            .is_some_and(|w| !matches!(w.frames.try_recv(), Err(TryRecvError::Empty)));
        if out_of_step {
            self.stop();
        }
        let worker = match self.worker.take() {
            Some(worker) => worker,
            None => self.start().map_err(ExtractError::Pack)?,
        };
        // On any failure the worker is dropped here, which kills it.
        let facts = self.exchange(&worker, request)?;
        self.worker = Some(worker);
        Ok(facts)
    }

    fn error(&self, what: impl Display) -> anyhow::Error {
        anyhow!("language pack `{}`: {what}", self.name)
    }

    fn fatal(&self, what: impl Display) -> ExtractError {
        ExtractError::Pack(self.error(what))
    }

    fn file_failure(&self, failure: FileFailure) -> ExtractError {
        ExtractError::File {
            pack: self.name.clone(),
            failure,
        }
    }

    /// Starts a worker and waits for its ready frame.
    fn start(&self) -> Result<Worker> {
        if let Some(pinned) = &self.pinned {
            for sha in [&pinned.grammar_sha256, &pinned.tags_sha256] {
                pinned
                    .cache
                    .read(sha)
                    .with_context(|| format!("language pack `{}`", self.name))?
                    .ok_or_else(|| not_installed(&self.name))?;
            }
        }
        let worker = self.spawn()?;
        let frame = self.next_frame(&worker, self.timeouts.startup, "become ready")?;
        let ready: Ready = serde_json::from_slice(&frame)
            .map_err(|e| self.error(format!("the worker's first frame is not `ready`: {e}")))?;
        if ready.protocol != PROTOCOL_VERSION {
            return Err(self.error(format!(
                "the worker speaks protocol {}, this build speaks {PROTOCOL_VERSION}",
                ready.protocol
            )));
        }
        Ok(worker)
    }

    fn spawn(&self) -> Result<Worker> {
        let mut command = Command::new(&self.worker_exe);
        command
            .arg("pack-worker")
            .arg("--name")
            .arg(&self.name)
            .arg("--grammar")
            .arg(&self.grammar)
            .arg("--tags")
            .arg(&self.tags);
        if let Some(pinned) = &self.pinned {
            // The check in `start` and the worker's read are separate
            // moments: the worker checks the bytes it actually loads.
            command
                .arg("--grammar-sha256")
                .arg(&pinned.grammar_sha256)
                .arg("--tags-sha256")
                .arg(&pinned.tags_sha256);
        }
        let mut child = command
            // Pipes, never the caller's own stdin or stdout: those may carry
            // JSON or a protocol stream of their own.
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                self.error(format!(
                    "cannot start the worker {}: {e}",
                    self.worker_exe.display()
                ))
            })?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let (requests, pending) = mpsc::sync_channel::<Vec<u8>>(1);
        let (answers, frames) = mpsc::sync_channel::<Frame>(1);
        // From here on an early return drops the worker, which kills it.
        let worker = Worker {
            child,
            requests,
            frames,
        };
        let (Some(mut stdin), Some(stdout)) = (stdin, stdout) else {
            return Err(self.error("the worker was started without pipes"));
        };
        // Writing happens on its own thread so that a worker that stops
        // reading cannot block the caller past the timeout.
        thread::Builder::new()
            .name(format!("concord-pack-{}-in", self.name))
            .spawn(move || {
                for frame in pending {
                    if stdin
                        .write_all(&frame)
                        .and_then(|()| stdin.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| self.error(format!("cannot start a thread: {e}")))?;
        thread::Builder::new()
            .name(format!("concord-pack-{}-out", self.name))
            .spawn(move || {
                let mut stdout = BufReader::new(stdout);
                loop {
                    let frame = match read_frame_bytes(&mut stdout) {
                        Ok(Some(payload)) => Ok(payload),
                        Ok(None) => Err(FrameError::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the worker closed its output",
                        ))),
                        Err(e) => Err(e),
                    };
                    let last = frame.is_err();
                    if answers.send(frame).is_err() || last {
                        break;
                    }
                }
            })
            .map_err(|e| self.error(format!("cannot start a thread: {e}")))?;
        Ok(worker)
    }

    /// The next frame the worker writes, within `limit`.
    fn next_frame(&self, worker: &Worker, limit: Duration, what: &str) -> Result<Vec<u8>> {
        match worker.frames.recv_timeout(limit) {
            Ok(Ok(payload)) => Ok(payload),
            Ok(Err(e)) => Err(self.error(format!("the worker failed to {what}: {e}"))),
            Err(RecvTimeoutError::Timeout) => Err(self.error(format!(
                "the worker did not {what} within {limit:?} and was stopped"
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(self.error(format!("the worker exited before it could {what}")))
            }
        }
    }

    /// Sends one file and reads its answer. Only what is decided by this
    /// file is a [`FileFailure`]: an error answer, the per-file timeout, an
    /// answer too large for a frame, and a worker that dies on the file. A
    /// worker that breaks the protocol is a broken pack.
    fn exchange(&self, worker: &Worker, request: Vec<u8>) -> Result<FileFacts, ExtractError> {
        worker
            .requests
            .try_send(request)
            .map_err(|_| self.fatal("the worker no longer reads requests"))?;
        let limit = self.timeouts.per_file;
        let frame = match worker.frames.recv_timeout(limit) {
            Ok(Ok(payload)) => payload,
            Ok(Err(FrameError::TooLarge(len))) => {
                return Err(self.file_failure(FileFailure::AnswerTooLarge(len)));
            }
            Ok(Err(FrameError::Io(_))) | Err(RecvTimeoutError::Disconnected) => {
                return Err(self.file_failure(FileFailure::Crashed));
            }
            Ok(Err(e)) => return Err(self.fatal(format!("the worker failed to answer: {e}"))),
            Err(RecvTimeoutError::Timeout) => {
                return Err(self.file_failure(FileFailure::Timeout(limit)));
            }
        };
        match serde_json::from_slice::<Response>(&frame) {
            Ok(Response::Facts(facts)) => Ok(facts),
            Ok(Response::Error(message)) => Err(self.file_failure(FileFailure::Refused(message))),
            Err(e) => Err(self.fatal(format!("the worker's answer is malformed: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_timeouts_are_a_minute_to_start_and_ten_seconds_a_file() {
        let t = Timeouts::default();
        assert_eq!(t.startup, Duration::from_secs(60));
        assert_eq!(t.per_file, Duration::from_secs(10));
    }

    #[test]
    fn a_name_that_could_not_be_a_pinned_language_never_reaches_a_command_line() {
        for name in ["", "a/b", "a\0b", "Python", "--grammar", "a b", "../x"] {
            assert!(
                Client::new("worker", name, "g", "t", Timeouts::default()).is_err(),
                "{name:?}"
            );
        }
        let client = Client::new("worker", "c_sharp", "g", "t", Timeouts::default()).unwrap();
        assert_eq!(client.name(), "c_sharp");
        assert!(!client.is_running());
    }

    #[test]
    fn a_worker_that_cannot_be_started_is_an_error_naming_the_pack() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-worker");
        let mut client = Client::new(missing, "python", "g", "t", Timeouts::default()).unwrap();
        let err = client.extract("x = 1").unwrap_err();
        assert!(matches!(err, ExtractError::Pack(_)), "{err:?}");
        let err = err.to_string();
        assert!(err.contains("language pack `python`"), "{err}");
        assert!(!client.is_running());
    }
}
