//! Receiving side: accepts one sender at a time and feeds its messages to
//! an input sink (CoreGraphics on macOS, or a printer for testing).

use crate::proto::{Conn, Msg};
use anyhow::Result;
use std::net::TcpListener;
use std::time::Duration;

/// Sender pings every 2 s; silence for longer means it is gone.
const READ_TIMEOUT: Duration = Duration::from_secs(6);

pub trait Sink {
    fn handle(&mut self, msg: Msg);
    /// Release every key and button still held.
    fn release_all(&mut self);
}

pub struct PrintSink;

impl Sink for PrintSink {
    fn handle(&mut self, msg: Msg) {
        if msg != Msg::Ping {
            println!("{msg:?}");
        }
    }

    fn release_all(&mut self) {
        println!("(release all)");
    }
}

pub fn run(bind: &str, psk: &[u8; 32], sink: &mut dyn Sink) -> Result<()> {
    let listener = TcpListener::bind(bind)?;
    println!("listening on {bind}");
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("accept: {e}");
                continue;
            }
        };
        let peer = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        let mut conn = match Conn::accept(stream, psk) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{peer}: {e:#}");
                continue;
            }
        };
        println!("{peer} connected");
        let err = loop {
            match conn.recv() {
                Ok(msgs) => msgs.into_iter().for_each(|m| sink.handle(m)),
                Err(e) => break e,
            }
        };
        sink.release_all();
        println!("{peer} disconnected: {err:#}");
    }
    Ok(())
}
