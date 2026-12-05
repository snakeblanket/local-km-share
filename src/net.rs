use crate::protocol::Msg;
use crate::secure::SecureWriter;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
/// A peer that sends nothing (not even heartbeats) for this long is considered gone.
pub const PEER_TIMEOUT: Duration = Duration::from_secs(5);

/// Something that can write one `Msg` to a stream. Only the encrypted channel implements
/// it: there is no plaintext session.
pub trait MsgWriter: Send {
    fn write_msg(&mut self, w: &mut TcpStream, m: &Msg) -> io::Result<()>;
}

impl MsgWriter for SecureWriter {
    fn write_msg(&mut self, w: &mut TcpStream, m: &Msg) -> io::Result<()> {
        SecureWriter::write_msg(self, w, m)
    }
}

/// Writes queued messages to `stream`; sends a heartbeat when idle.
/// Exits (and shuts the socket down so the reader notices) when the channel closes or a write fails.
pub fn writer_loop_with<W: MsgWriter>(mut stream: TcpStream, rx: Receiver<Msg>, mut writer: W) {
    loop {
        let msg = match rx.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => Msg::Heartbeat,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if writer.write_msg(&mut stream, &msg).is_err() {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}
