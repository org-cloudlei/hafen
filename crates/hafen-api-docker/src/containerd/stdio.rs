//! The host side of a process's standard streams: one connection to the guest's `STDIO_PORT`
//! per process (`hafen-init`'s `stdio`).
//!
//! [`open`] asks the guest for FIFOs (`StdioOpen` → `StdioReady`); their paths go into
//! `tasks.Create`/`tasks.Exec`, so containerd's shim connects the process to them. [`Relay::start`]
//! then turns the connection into a [`ProcessIo`]: one task reads output chunks until the guest
//! marks the end of the output (an empty stdout chunk; older guests close the connection instead),
//! another (only with stdin) writes the client's input as chunks and an empty chunk when the input
//! ends. Both wait on the socket's readiness; nothing polls.
//!
//! The host, not the guest, closes the connection once the output has ended, so the connection
//! never goes away while output is still on its way. Before, the guest closed its end right after
//! its last write; with a slow client (`docker run` read at a few MB/s) megabytes were still in
//! flight between the guest and `hafend` then, and `docker run` lost part of them (#55).
//!
//! The shim keeps a write end of the stdin FIFO open itself (for `tasks.CloseIO`), so the guest
//! closing its end is not enough for the process to see EOF: when the input ends, the relay also
//! runs the caller's `close_stdin` (`tasks.CloseIO` with `stdin`), as containerd's own clients do.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use hafen_guest_api::stdio::{self as chunks, ChunkDecoder, STDERR, STDIN, STDOUT};
use hafen_guest_api::v1::{StdioOpen, StdioReady};
use hafen_guest_api::{HEADER_LEN, MAX_FRAME_LEN, encode_frame};
use hyper::body::Bytes;
use prost::Message as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

use crate::containers::runtime::{Output, OutputStream, ProcessIo, Stdio};

/// How long the guest may take to create the FIFOs.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Output chunks buffered before the relay stops reading (back-pressure up to the process).
const OUTPUT_BUFFER: usize = 32;

/// Input chunks buffered before senders wait.
const INPUT_BUFFER: usize = 16;

/// Read size on the connection.
const READ_LEN: usize = 64 << 10;

/// The FIFO paths in the guest, for containerd.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Paths {
    pub stdin: String,
    pub stdout: String,
    pub stderr: String,
}

/// A connection whose FIFOs are ready; the process is not connected yet.
#[derive(Debug)]
pub struct Relay {
    stream: UnixStream,
    stdin: bool,
}

/// Asks the guest for the FIFOs of one process on `stream` (a fresh connection to
/// `STDIO_PORT`).
pub async fn open(mut stream: UnixStream, stdio: Stdio) -> Result<(Paths, Relay), String> {
    let request = StdioOpen {
        stdin: stdio.stdin,
        terminal: stdio.terminal,
        end_of_output: true,
    };
    let handshake = async {
        let frame = encode_frame(&request).map_err(io::Error::other)?;
        stream.write_all(&frame).await?;
        let mut header = [0; HEADER_LEN];
        stream.read_exact(&mut header).await?;
        let len = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
        if len > MAX_FRAME_LEN {
            return Err(io::Error::other("oversized StdioReady"));
        }
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).await?;
        StdioReady::decode(payload.as_slice()).map_err(io::Error::other)
    };
    let ready = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
        .await
        .map_err(|_| "the guest did not prepare the standard streams in time".to_owned())?
        .map_err(|error| format!("cannot prepare the standard streams in the guest: {error}"))?;
    if !ready.error.is_empty() {
        return Err(ready.error);
    }
    let paths = Paths {
        stdin: ready.stdin,
        stdout: ready.stdout,
        stderr: ready.stderr,
    };
    Ok((
        paths,
        Relay {
            stream,
            stdin: stdio.stdin,
        },
    ))
}

impl Relay {
    /// Starts relaying; call once the process is connected to the FIFOs. `close_stdin` runs
    /// once the input has ended and the guest was told so.
    #[must_use]
    pub fn start(self, close_stdin: impl Future<Output = ()> + Send + 'static) -> ProcessIo {
        let stream = Arc::new(self.stream);
        let (output, receiver) = mpsc::channel(OUTPUT_BUFFER);
        let (done, finished) = oneshot::channel::<()>();
        tokio::spawn(read_output(Arc::clone(&stream), output, done));
        let stdin = self.stdin.then(|| {
            let (sender, input) = mpsc::channel(INPUT_BUFFER);
            tokio::spawn(write_input(stream, input, finished, close_stdin));
            sender
        });
        ProcessIo {
            stdin,
            output: receiver,
        }
    }
}

/// Reads output chunks until the guest marks the end of the output or closes the connection; the
/// connection closes once this returns (and the input side, which then ends too). If nobody takes
/// the output any more, it is read and dropped, so the process never blocks on it.
async fn read_output(
    stream: Arc<UnixStream>,
    output: mpsc::Sender<Output>,
    _done: oneshot::Sender<()>,
) {
    let mut decoder = ChunkDecoder::new();
    let mut buf = vec![0; READ_LEN];
    let mut discard = false;
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut buf) {
            Ok(0) => return,
            Ok(n) => decoder.push(&buf[..n]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => {
                tracing::debug!(%error, "the stdio connection failed");
                return;
            }
        }
        loop {
            let (stream_id, data) = match decoder.next_chunk() {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "invalid output from the guest");
                    return;
                }
            };
            let stream_kind = match stream_id {
                STDOUT => OutputStream::Stdout,
                STDERR => OutputStream::Stderr,
                _ => {
                    tracing::warn!(stream_id, "the guest sent output on stdin");
                    return;
                }
            };
            if data.is_empty() {
                if stream_kind == OutputStream::Stdout {
                    // The end of the output: everything before it was read.
                    return;
                }
                continue;
            }
            if discard {
                continue;
            }
            let chunk = Output {
                stream: stream_kind,
                data: Bytes::from(data),
            };
            discard = output.send(chunk).await.is_err();
        }
    }
}

/// Writes the input as chunks; an empty chunk once every sender is gone. Ends with the output.
async fn write_input(
    stream: Arc<UnixStream>,
    mut input: mpsc::Receiver<Bytes>,
    mut output_done: oneshot::Receiver<()>,
    close_stdin: impl Future<Output = ()>,
) {
    loop {
        let data = tokio::select! {
            data = input.recv() => data,
            _ = &mut output_done => return,
        };
        let mut frame = Vec::new();
        match &data {
            Some(data) if data.is_empty() => continue,
            Some(data) => chunks::encode(STDIN, data, &mut frame),
            None => chunks::encode(STDIN, b"", &mut frame),
        }
        if write_all(&stream, &frame).await.is_err() {
            return;
        }
        if data.is_none() {
            close_stdin.await;
            return;
        }
    }
}

async fn write_all(stream: &UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.writable().await?;
        match stream.try_write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::FrameDecoder;

    use super::*;

    /// Bound on anything a test waits for, so a hang fails instead of blocking the run.
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Plays the guest: answers the handshake, then returns the guest end.
    async fn guest(mut guest: UnixStream, ready: StdioReady) -> (StdioOpen, UnixStream) {
        let mut decoder = FrameDecoder::new();
        let mut buf = [0; 256];
        let open = loop {
            let n = guest.read(&mut buf).await.expect("read");
            decoder.push(&buf[..n]);
            if let Some(open) = decoder.next_frame::<StdioOpen>().expect("valid") {
                break open;
            }
        };
        guest
            .write_all(&encode_frame(&ready).expect("encode"))
            .await
            .expect("answer");
        (open, guest)
    }

    #[tokio::test]
    async fn relays_input_and_output() {
        let (host, guest_end) = UnixStream::pair().expect("pair");
        let ready = StdioReady {
            stdin: "/run/hafen/stdio/0/stdin".to_owned(),
            stdout: "/run/hafen/stdio/0/stdout".to_owned(),
            stderr: "/run/hafen/stdio/0/stderr".to_owned(),
            error: String::new(),
        };
        let guest_side = tokio::spawn(guest(guest_end, ready));
        let stdio = Stdio {
            stdin: true,
            terminal: false,
        };
        let (paths, relay) = open(host, stdio).await.expect("open");
        let (request, mut guest_end) = guest_side.await.expect("guest");
        assert!(request.stdin && !request.terminal);
        assert_eq!(paths.stdout, "/run/hafen/stdio/0/stdout");

        let (closed, stdin_closed) = oneshot::channel();
        let mut io = relay.start(async move {
            let _ = closed.send(());
        });
        let input = io.stdin.take().expect("stdin");
        input
            .send(Bytes::from_static(b"hello"))
            .await
            .expect("send");
        drop(input);
        let mut expected = Vec::new();
        chunks::encode(STDIN, b"hello", &mut expected);
        chunks::encode(STDIN, b"", &mut expected);
        let mut received = vec![0; expected.len()];
        guest_end.read_exact(&mut received).await.expect("input");
        assert_eq!(received, expected);
        stdin_closed.await.expect("stdin closed through containerd");

        let mut output = Vec::new();
        chunks::encode(STDOUT, b"out", &mut output);
        chunks::encode(STDERR, b"err", &mut output);
        guest_end.write_all(&output).await.expect("output");
        drop(guest_end);
        let mut got = Vec::new();
        while let Some(chunk) = io.output.recv().await {
            got.push(chunk);
        }
        assert_eq!(
            got,
            vec![
                Output {
                    stream: OutputStream::Stdout,
                    data: Bytes::from_static(b"out")
                },
                Output {
                    stream: OutputStream::Stderr,
                    data: Bytes::from_static(b"err")
                },
            ]
        );
    }

    /// #55: the guest marks the end of the output and leaves closing the connection to the host,
    /// which reads (slowly, like a slow `docker run` client) up to the marker and then closes it,
    /// with stdin still open on its side.
    #[tokio::test]
    async fn reads_to_the_end_marker_and_then_closes_the_connection() {
        const OUTPUT_LEN: usize = 1 << 20;
        let (host, guest_end) = UnixStream::pair().expect("pair");
        let ready = StdioReady {
            stdin: "/run/hafen/stdio/1/stdin".to_owned(),
            stdout: "/run/hafen/stdio/1/stdout".to_owned(),
            stderr: "/run/hafen/stdio/1/stderr".to_owned(),
            error: String::new(),
        };
        let guest_side = tokio::spawn(guest(guest_end, ready));
        let stdio = Stdio {
            stdin: true,
            terminal: false,
        };
        let (_, relay) = open(host, stdio).await.expect("open");
        let (request, mut guest_end) = guest_side.await.expect("guest");
        assert!(request.end_of_output, "the host asks for the end marker");
        let mut io = relay.start(async {});
        let _input = io.stdin.take().expect("stdin");

        let payload: Vec<u8> = (0..OUTPUT_LEN)
            .map(|i| u8::try_from(i % 251).expect("< 251"))
            .collect();
        let (mut want_stdout, mut want_stderr) = (Vec::new(), Vec::new());
        let mut frames = Vec::new();
        for (i, piece) in payload.chunks(32 << 10).enumerate() {
            let (stream, want) = if i % 4 == 3 {
                (STDERR, &mut want_stderr)
            } else {
                (STDOUT, &mut want_stdout)
            };
            chunks::encode(stream, piece, &mut frames);
            want.extend_from_slice(piece);
        }
        // An empty stderr chunk is no marker; the empty stdout chunk is.
        chunks::encode(STDERR, b"", &mut frames);
        chunks::encode(STDOUT, b"", &mut frames);
        let guest_writes = tokio::spawn(async move {
            guest_end.write_all(&frames).await.expect("output");
            // The guest keeps its end open until the host closes the connection.
            let mut rest = Vec::new();
            tokio::time::timeout(TIMEOUT, guest_end.read_to_end(&mut rest))
                .await
                .expect("the host closes the connection after the marker")
                .expect("read");
            rest
        });

        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        while let Some(chunk) = tokio::time::timeout(TIMEOUT, io.output.recv())
            .await
            .expect("output or its end")
        {
            match chunk.stream {
                OutputStream::Stdout => stdout.extend_from_slice(&chunk.data),
                OutputStream::Stderr => stderr.extend_from_slice(&chunk.data),
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(stdout.len(), want_stdout.len());
        assert_eq!(stderr.len(), want_stderr.len());
        assert!(
            stdout == want_stdout && stderr == want_stderr,
            "byte-exact output"
        );
        assert_eq!(guest_writes.await.expect("guest"), b"", "no input was sent");
    }

    #[tokio::test]
    async fn reports_the_guests_error() {
        let (host, guest_end) = UnixStream::pair().expect("pair");
        let ready = StdioReady {
            error: "no space left".to_owned(),
            ..StdioReady::default()
        };
        tokio::spawn(guest(guest_end, ready));
        let error = open(host, Stdio::default()).await.expect_err("fails");
        assert_eq!(error, "no space left");
    }
}
