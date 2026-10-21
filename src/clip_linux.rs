//! Wayland clipboard via wl-clipboard (`wl-paste --watch`, `wl-copy`).

use crate::data::{Clip, Clipboard, Job, MAX_CLIP};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::Duration;

const TEXT_TYPES: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];
/// Set by KeePassXC, Bitwarden & co. for passwords: never sync those.
const SECRET_HINT: &str = "x-kde-passwordManagerHint";

pub struct WaylandClipboard;

impl Clipboard for WaylandClipboard {
    fn set(&self, clip: &Clip) {
        let (mime, data) = match clip {
            Clip::Text(t) => ("text/plain;charset=utf-8", t.as_bytes()),
            Clip::Png(p) => ("image/png", p.as_slice()),
        };
        // wl-copy forks into the background to serve the selection.
        let child = Command::new("wl-copy")
            .args(["--type", mime])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn();
        match child {
            Ok(mut c) => {
                if let Some(mut stdin) = c.stdin.take() {
                    let _ = stdin.write_all(data);
                }
                let _ = c.wait();
            }
            Err(e) => eprintln!("wl-copy: {e}"),
        }
    }
}

fn paste(args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("wl-paste")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

fn current() -> Option<Clip> {
    let types = String::from_utf8(paste(&["--list-types"])?).ok()?;
    let types: Vec<&str> = types.lines().collect();
    if types.contains(&SECRET_HINT) {
        return None;
    }
    // Prefer text: apps copying text often add a rendered image too.
    if let Some(t) = TEXT_TYPES.iter().find(|t| types.contains(t)) {
        let data = paste(&["--no-newline", "--type", t])?;
        if data.is_empty() || data.len() > MAX_CLIP {
            return None;
        }
        return Some(Clip::Text(String::from_utf8_lossy(&data).into_owned()));
    }
    if types.contains(&"image/png") {
        let data = paste(&["--type", "image/png"])?;
        return (!data.is_empty() && data.len() <= MAX_CLIP).then_some(Clip::Png(data));
    }
    None
}

/// Reports every clipboard change as a job, for the life of the process.
pub fn watch(jobs: Sender<Job>) {
    std::thread::spawn(move || {
        loop {
            // `wl-paste --watch CMD` runs CMD on every change; we only use it
            // as a trigger and read the content ourselves.
            let child = Command::new("wl-paste")
                .args(["--watch", "echo"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            match child {
                Ok(mut c) => {
                    let stdout = c.stdout.take().unwrap();
                    for _ in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if let Some(clip) = current() {
                            if jobs.send(Job::Clip(clip)).is_err() {
                                let _ = c.kill();
                                return;
                            }
                        }
                    }
                    let _ = c.wait();
                }
                Err(e) => eprintln!("wl-paste: {e}"),
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}
