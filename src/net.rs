use crate::protocol::{write_msg_buf, Msg};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
/// A peer that sends nothing (not even heartbeats) for this long is considered gone.
pub const PEER_TIMEOUT: Duration = Duration::from_secs(5);

/// Writes queued messages to `stream`; sends a heartbeat when idle.
/// Exits (and shuts the socket down so the reader notices) when the channel closes or a write fails.
pub fn writer_loop(mut stream: TcpStream, rx: Receiver<Msg>) {
    let mut buf = Vec::with_capacity(256);
    loop {
        let msg = match rx.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => Msg::Heartbeat,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if write_msg_buf(&mut stream, &msg, &mut buf).is_err() {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}
