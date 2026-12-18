//! Host side of the TCP scenarios: one transfer to or from the container's `guest.py serve`
//! through the engine's published port on `127.0.0.1`.
//!
//! Protocol (big-endian, see `guest.py`): one command byte and a u64 count. Upload `U n`: the
//! host sends `n` bytes, the container answers with the u64 count it received. Download `D n`:
//! the container sends `n` bytes. Ping `P 0`: the container answers `P`.
//!
//! Timer boundaries, the same in both directions and for every engine: the connection is opened
//! untimed; the timer starts before the command is written and stops when the upload's count
//! arrived or the last downloaded byte was read.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Transfer chunk on the host, like `guest.py` and `bench-net`.
pub(crate) const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    /// Host → container.
    Upload,
    /// Container → host.
    Download,
}

fn header(command: u8, n: u64) -> [u8; 9] {
    let mut h = [0; 9];
    h[0] = command;
    h[1..].copy_from_slice(&n.to_be_bytes());
    h
}

/// Sends `n` bytes and checks the container's count.
pub(crate) fn upload<S: Read + Write>(stream: &mut S, n: u64, chunk: &[u8]) -> io::Result<()> {
    stream.write_all(&header(b'U', n))?;
    let mut left = n;
    while left > 0 {
        let k = usize::try_from(left).map_or(chunk.len(), |l| l.min(chunk.len()));
        stream.write_all(&chunk[..k])?;
        left -= k as u64;
    }
    stream.flush()?;
    let mut count = [0; 8];
    stream.read_exact(&mut count)?;
    let got = u64::from_be_bytes(count);
    if got != n {
        return Err(io::Error::other(format!(
            "the container received {got} of {n} bytes"
        )));
    }
    Ok(())
}

/// Receives `n` bytes; fails if the container sends fewer.
pub(crate) fn download<S: Read + Write>(stream: &mut S, n: u64, buf: &mut [u8]) -> io::Result<()> {
    stream.write_all(&header(b'D', n))?;
    stream.flush()?;
    let mut got = 0u64;
    while got < n {
        let want = usize::try_from(n - got).map_or(buf.len(), |l| l.min(buf.len()));
        let k = stream.read(&mut buf[..want])?;
        if k == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the container sent {got} of {n} bytes"),
            ));
        }
        got += k as u64;
    }
    Ok(())
}

/// Checks that the server answers.
pub(crate) fn ping<S: Read + Write>(stream: &mut S) -> io::Result<()> {
    stream.write_all(&header(b'P', 0))?;
    let mut answer = [0; 1];
    stream.read_exact(&mut answer)?;
    if answer != *b"P" {
        return Err(io::Error::other("unexpected answer to ping"));
    }
    Ok(())
}

fn connect(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// One timed transfer of `n` bytes (blocking; run it on a blocking thread).
pub(crate) fn measure(
    addr: SocketAddr,
    direction: Direction,
    n: u64,
    timeout: Duration,
) -> io::Result<Duration> {
    let mut stream = connect(addr, timeout)?;
    let mut buf = vec![0x5a; CHUNK];
    let start = Instant::now();
    match direction {
        Direction::Upload => upload(&mut stream, n, &buf)?,
        Direction::Download => download(&mut stream, n, &mut buf)?,
    }
    Ok(start.elapsed())
}

/// Waits until the server at `addr` answers a ping, up to `timeout` (blocking). A published port
/// can accept connections before the container listens, so a failed ping is retried.
pub(crate) fn wait_ready(addr: SocketAddr, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let attempt = connect(addr, Duration::from_secs(2)).and_then(|mut s| ping(&mut s));
        match attempt {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    /// A Rust stand-in for `guest.py serve` with the same protocol; `short` sends fewer bytes.
    fn server(short: u64) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut conn = conn;
                let mut h = [0; 9];
                if conn.read_exact(&mut h).is_err() {
                    continue;
                }
                let n = u64::from_be_bytes(h[1..].try_into().expect("8 bytes"));
                match h[0] {
                    b'P' => {
                        let _ = conn.write_all(b"P");
                    }
                    b'U' => {
                        let got = io::copy(&mut (&mut conn).take(n), &mut io::sink()).unwrap_or(0);
                        let _ = conn.write_all(&(got - short.min(got)).to_be_bytes());
                    }
                    b'D' => {
                        let _ = io::copy(&mut io::repeat(0).take(n - short), &mut conn);
                    }
                    _ => {}
                }
            }
        });
        addr
    }

    #[test]
    fn transfers_in_both_directions() {
        let addr = server(0);
        wait_ready(addr, Duration::from_secs(5)).expect("ready");
        let t = Duration::from_secs(10);
        // Not a multiple of the chunk size.
        let n = 3 * CHUNK as u64 + 12_345;
        assert!(measure(addr, Direction::Upload, n, t).is_ok());
        assert!(measure(addr, Direction::Download, n, t).is_ok());
        assert!(measure(addr, Direction::Upload, 0, t).is_ok());
    }

    #[test]
    fn short_transfers_fail() {
        let addr = server(1);
        let t = Duration::from_secs(10);
        let up = measure(addr, Direction::Upload, 1000, t).unwrap_err();
        assert!(up.to_string().contains("received 999 of 1000"), "{up}");
        let down = measure(addr, Direction::Download, 1000, t).unwrap_err();
        assert!(down.to_string().contains("sent 999 of 1000"), "{down}");
    }

    #[test]
    fn headers_are_big_endian() {
        assert_eq!(header(b'U', 0x0102), [b'U', 0, 0, 0, 0, 0, 0, 1, 2]);
    }
}
