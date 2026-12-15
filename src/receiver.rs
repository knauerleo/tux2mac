//! Receiving side: accepts the sender's connections. Input goes to a sink
//! (CoreGraphics on macOS, or a printer for testing) on the calling thread;
//! the data channel (clipboard, files) runs on its own thread.

use crate::data::{self, Clip, Clipboard, Events, Job, Shared};
use crate::proto::{Channel, Conn, Msg};
use anyhow::Result;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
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

pub struct PrintClipboard;

impl Clipboard for PrintClipboard {
    fn set(&self, clip: &Clip) {
        match clip {
            Clip::Text(t) => println!("clipboard: {t:?}"),
            Clip::Png(p) => println!("clipboard: PNG, {} bytes", p.len()),
        }
    }
}

/// Reports received files as a desktop notification.
pub struct NotifyEvents;

impl Events for NotifyEvents {
    fn sending(&self, _: Option<(&str, u64, u64)>) {}

    fn sent(&self, _: &[String]) {}

    fn received(&self, paths: &[PathBuf]) {
        let names: Vec<String> = paths
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        println!(
            "received {}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        notify("Empfangen (Downloads)", &data::describe(&names));
    }

    fn failed(&self, message: &str) {
        eprintln!("transfer failed: {message}");
    }
}

#[cfg(target_os = "macos")]
fn notify(title: &str, body: &str) {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"tux2mac\" subtitle \"{}\"",
        q(body),
        q(title)
    );
    data::spawn_quiet("osascript", &["-e", &script]);
}

#[cfg(not(target_os = "macos"))]
fn notify(title: &str, body: &str) {
    data::spawn_quiet(
        "notify-send",
        &["-a", "tux2mac", &format!("tux2mac: {title}"), body],
    );
}

pub struct DataSide {
    pub clipboard: Arc<dyn Clipboard>,
    /// Local clipboard changes. Shared by successive connections.
    pub jobs: Mutex<Receiver<Job>>,
    pub shared: Arc<Shared>,
    pub dest_dir: PathBuf,
}

enum Input {
    Msgs(Vec<Msg>),
    /// An input connection ended.
    Gone,
}

fn handle_conn(
    conn: Conn,
    channel: Channel,
    peer: &str,
    data: &DataSide,
    input: &mpsc::Sender<Input>,
) {
    println!("{peer} connected ({channel:?})");
    let err = match channel {
        Channel::Input => {
            let mut conn = conn;
            let err = loop {
                match conn.recv() {
                    Ok(msgs) => {
                        if input.send(Input::Msgs(msgs)).is_err() {
                            return;
                        }
                    }
                    Err(e) => break e,
                }
            };
            let _ = input.send(Input::Gone);
            err
        }
        Channel::Data => {
            // A reconnect waits here until the old link has timed out.
            let jobs = data.jobs.lock().unwrap();
            let r = data::run_link(
                conn,
                &jobs,
                data.clipboard.as_ref(),
                &NotifyEvents,
                &data.shared,
                &data.dest_dir,
            );
            match r {
                Ok(()) => return,
                Err(e) => e,
            }
        }
    };
    println!("{peer} disconnected ({channel:?}): {err:#}");
}

pub fn run(bind: &str, psk: &[u8; 32], sink: &mut dyn Sink, data: Arc<DataSide>) -> Result<()> {
    let listener = TcpListener::bind(bind)?;
    println!(
        "listening on {bind}, files go to {}",
        data.dest_dir.display()
    );
    let (tx, rx) = mpsc::channel();
    let psk = *psk;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("accept: {e}");
                    continue;
                }
            };
            let (tx, data) = (tx.clone(), data.clone());
            std::thread::spawn(move || {
                let peer = stream
                    .peer_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_default();
                if let Err(e) = stream.set_read_timeout(Some(READ_TIMEOUT)) {
                    eprintln!("{peer}: {e}");
                    return;
                }
                match Conn::accept(stream, &psk) {
                    Ok((conn, channel)) => handle_conn(conn, channel, &peer, &data, &tx),
                    Err(e) => eprintln!("{peer}: {e:#}"),
                }
            });
        }
    });
    // The sink stays on this thread: CoreGraphics objects aren't Send.
    for input in rx {
        match input {
            Input::Msgs(msgs) => msgs.into_iter().for_each(|m| sink.handle(m)),
            Input::Gone => sink.release_all(),
        }
    }
    Ok(())
}

pub fn default_dest_dir() -> PathBuf {
    data::downloads_dir()
}

