//! The data channel: clipboard sync and file transfer, in both directions.
//! Platform code supplies a `Clipboard` and `Events`; everything else is
//! shared between the PC and the Mac side.

use crate::proto::{BlobKind, CHUNK_SIZE, Conn, DataMsg};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PING_INTERVAL: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(6);
/// Larger clipboard contents are not synced.
pub const MAX_CLIP: usize = 32 << 20;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Clip {
    Text(String),
    Png(Vec<u8>),
}

impl Clip {
    fn hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        Hash::hash(self, &mut h);
        h.finish()
    }
}

pub trait Clipboard: Send + Sync {
    fn set(&self, clip: &Clip);
}

/// Callbacks into the platform (status display, notifications).
pub trait Events: Send + Sync {
    /// The data connection came up or went down.
    fn link(&self, _up: bool) {}
    /// Outgoing transfer progress; `None` when it is finished.
    fn sending(&self, progress: Option<(&str, u64, u64)>);
    fn sent(&self, names: &[String]);
    fn received(&self, paths: &[PathBuf]);
    fn failed(&self, message: &str);
}

pub enum Job {
    /// The local clipboard changed.
    Clip(Clip),
    // Only the PC sends files and decides about clipboard sync, so far.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Files(Vec<PathBuf>),
    /// PC only: clipboard sync was switched on or off.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ClipboardSync(bool),
}

/// State that outlives a single connection.
pub struct Shared {
    /// The PC decides whether the clipboard is synced; the Mac follows.
    controls_sync: bool,
    pub connected: AtomicBool,
    pub clipboard_sync: AtomicBool,
    /// Hash of the clipboard content last sent or received, so a clipboard
    /// we just set ourselves isn't echoed back.
    last_clip: Mutex<Option<u64>>,
}

impl Shared {
    pub fn new(controls_sync: bool) -> Arc<Shared> {
        Arc::new(Shared {
            controls_sync,
            connected: AtomicBool::new(false),
            clipboard_sync: AtomicBool::new(true),
            last_clip: Mutex::new(None),
        })
    }

    /// Records `clip` as current; false if it already was.
    fn note_clip(&self, clip: &Clip) -> bool {
        let h = clip.hash();
        let mut last = self.last_clip.lock().unwrap();
        if *last == Some(h) {
            return false;
        }
        *last = Some(h);
        true
    }
}

pub fn downloads_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Downloads")
}

/// Runs one data connection until it fails. `jobs` is shared across
/// reconnects; queued jobs are handled by the next connection.
pub fn run_link(
    conn: Conn,
    jobs: &Receiver<Job>,
    clipboard: &dyn Clipboard,
    events: &dyn Events,
    shared: &Shared,
    dest_dir: &Path,
) -> Result<()> {
    conn.set_read_timeout(Some(READ_TIMEOUT))?;
    let (reader, mut writer) = conn.split()?;
    shared.connected.store(true, Ordering::SeqCst);
    events.link(true);
    let result = std::thread::scope(|scope| {
        let reader_thread = scope.spawn(|| {
            let mut reader = reader;
            let r = read_loop(&mut reader, clipboard, events, shared, dest_dir);
            // Unblocks the writer: its next write fails.
            reader.shutdown();
            r
        });
        let w = write_loop(&mut writer, jobs, events, shared, || {
            reader_thread.is_finished()
        });
        writer.shutdown();
        let r = reader_thread.join().unwrap();
        w.and(r)
    });
    shared.connected.store(false, Ordering::SeqCst);
    events.link(false);
    result
}

fn send(w: &mut Conn, msg: &DataMsg) -> Result<()> {
    w.send_raw(&msg.encode())
}

fn write_loop(
    w: &mut Conn,
    jobs: &Receiver<Job>,
    events: &dyn Events,
    shared: &Shared,
    reader_done: impl Fn() -> bool,
) -> Result<()> {
    let mut next_id = 0u32;
    if shared.controls_sync {
        let on = shared.clipboard_sync.load(Ordering::SeqCst);
        send(w, &DataMsg::ClipboardSync(on))?;
    }
    loop {
        if reader_done() {
            bail!("connection closed");
        }
        let job = match jobs.recv_timeout(PING_INTERVAL) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                send(w, &DataMsg::Ping)?;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match job {
            Job::Clip(clip) => {
                if !shared.clipboard_sync.load(Ordering::SeqCst) || !shared.note_clip(&clip) {
                    continue;
                }
                let (kind, data) = match &clip {
                    Clip::Text(t) => (BlobKind::ClipText, t.as_bytes()),
                    Clip::Png(p) => (BlobKind::ClipPng, p.as_slice()),
                };
                next_id += 1;
                send_blob(
                    w,
                    next_id,
                    kind,
                    "",
                    data.len() as u64,
                    &mut &data[..],
                    &mut |_| {},
                )?;
            }
            Job::ClipboardSync(on) => send(w, &DataMsg::ClipboardSync(on))?,
            Job::Files(paths) => {
                let result = send_files(w, &mut next_id, &paths, events);
                events.sending(None);
                match result {
                    Ok(names) => events.sent(&names),
                    Err(e) => {
                        // A blob may be half sent; the connection restarts.
                        events.failed(&format!("{e:#}"));
                        return Err(e);
                    }
                }
            }
        }
    }
}

/// Expands directories into (absolute path, relative name) pairs.
fn collect_files(path: &Path, rel: PathBuf, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    let meta = std::fs::metadata(path).with_context(|| format!("{}", path.display()))?;
    if meta.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            collect_files(&e.path(), rel.join(e.file_name()), out)?;
        }
    } else if meta.is_file() {
        let name = rel.to_str().context("file name is not UTF-8")?.to_string();
        out.push((path.to_path_buf(), name));
    }
    Ok(())
}

fn send_files(
    w: &mut Conn,
    next_id: &mut u32,
    paths: &[PathBuf],
    events: &dyn Events,
) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let mut top_names = Vec::new();
    for p in paths {
        let name = p.file_name().context("path has no file name")?;
        top_names.push(name.to_string_lossy().into_owned());
        if let Err(e) = collect_files(p, PathBuf::from(name), &mut files) {
            eprintln!("skipping {}: {e:#}", p.display());
        }
    }
    let total: u64 = files
        .iter()
        .map(|(p, _)| std::fs::metadata(p).map_or(0, |m| m.len()))
        .sum();
    let label = match top_names.as_slice() {
        [one] => one.clone(),
        many => format!("{} Dateien", many.len()),
    };
    let mut done = 0u64;
    let mut last_report = Instant::now() - PROGRESS_INTERVAL;
    events.sending(Some((&label, 0, total)));
    for (path, name) in files {
        let mut f = File::open(&path).with_context(|| format!("{}", path.display()))?;
        let size = f.metadata()?.len();
        *next_id += 1;
        send_blob(w, *next_id, BlobKind::File, &name, size, &mut f, &mut |n| {
            done += n;
            if last_report.elapsed() >= PROGRESS_INTERVAL {
                last_report = Instant::now();
                events.sending(Some((&label, done, total)));
            }
        })?;
    }
    Ok(top_names)
}

fn send_blob(
    w: &mut Conn,
    id: u32,
    kind: BlobKind,
    name: &str,
    size: u64,
    src: &mut dyn Read,
    progress: &mut dyn FnMut(u64),
) -> Result<()> {
    send(
        w,
        &DataMsg::Start {
            id,
            kind,
            size,
            name: name.to_string(),
        },
    )?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        send(
            w,
            &DataMsg::Chunk {
                id,
                data: buf[..n].to_vec(),
            },
        )?;
        progress(n as u64);
    }
    send(w, &DataMsg::End { id })
}

enum Incoming {
    Clip {
        kind: BlobKind,
        data: Vec<u8>,
    },
    File {
        part: PathBuf,
        dest: PathBuf,
        file: File,
    },
}

/// Turns a received relative name into a path below `dir`, refusing
/// anything that could escape it, and avoiding existing files.
fn safe_dest(dir: &Path, name: &str) -> Result<PathBuf> {
    let mut rel = PathBuf::new();
    for c in Path::new(name).components() {
        match c {
            Component::Normal(part) => rel.push(part),
            _ => bail!("refusing file name {name:?}"),
        }
    }
    if rel.as_os_str().is_empty() {
        bail!("empty file name");
    }
    let dest = dir.join(&rel);
    if !dest.exists() {
        return Ok(dest);
    }
    let stem = dest
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let ext = dest
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 1.. {
        let candidate = dest.with_file_name(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    unreachable!()
}

fn read_loop(
    r: &mut Conn,
    clipboard: &dyn Clipboard,
    events: &dyn Events,
    shared: &Shared,
    dest_dir: &Path,
) -> Result<()> {
    let mut incoming: HashMap<u32, Incoming> = HashMap::new();
    // Files of one batch: reported together once the stream goes quiet.
    let mut received: Vec<PathBuf> = Vec::new();
    // Top-level directories created for this batch, so a second file in
    // the same folder lands next to the first instead of in "x (1)/".
    let mut batch_dirs: HashMap<String, PathBuf> = HashMap::new();
    let result = (|| -> Result<()> {
        loop {
            let msg = DataMsg::decode(r.recv_raw()?)?;
            match msg {
                DataMsg::Ping => {
                    if !received.is_empty() && incoming.is_empty() {
                        events.received(&received);
                        received.clear();
                        batch_dirs.clear();
                    }
                }
                DataMsg::ClipboardSync(on) => {
                    if !shared.controls_sync {
                        shared.clipboard_sync.store(on, Ordering::SeqCst);
                    }
                }
                DataMsg::Start {
                    id,
                    kind,
                    size,
                    name,
                } => {
                    let entry = match kind {
                        BlobKind::ClipText | BlobKind::ClipPng => {
                            if size as usize > MAX_CLIP {
                                bail!("clipboard too large");
                            }
                            Incoming::Clip {
                                kind,
                                data: Vec::with_capacity(size as usize),
                            }
                        }
                        BlobKind::File => {
                            let dest = match name.split_once('/') {
                                Some((top, rest)) => {
                                    let dir = match batch_dirs.get(top) {
                                        Some(d) => d.clone(),
                                        None => {
                                            let d = safe_dest(dest_dir, top)?;
                                            batch_dirs.insert(top.to_string(), d.clone());
                                            d
                                        }
                                    };
                                    safe_dest(&dir, rest)?
                                }
                                None => safe_dest(dest_dir, &name)?,
                            };
                            if let Some(parent) = dest.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            let mut part = dest.clone().into_os_string();
                            part.push(".tux2mac-part");
                            let part = PathBuf::from(part);
                            let file = File::create(&part)
                                .with_context(|| format!("{}", part.display()))?;
                            Incoming::File { part, dest, file }
                        }
                    };
                    incoming.insert(id, entry);
                }
                DataMsg::Chunk { id, data } => match incoming.get_mut(&id) {
                    Some(Incoming::Clip { data: buf, .. }) => {
                        if buf.len() + data.len() > MAX_CLIP {
                            bail!("clipboard too large");
                        }
                        buf.extend_from_slice(&data);
                    }
                    Some(Incoming::File { file, .. }) => file.write_all(&data)?,
                    None => bail!("chunk for unknown transfer {id}"),
                },
                DataMsg::End { id } => match incoming.remove(&id) {
                    Some(Incoming::Clip { kind, data }) => {
                        let clip = match kind {
                            BlobKind::ClipText => Clip::Text(String::from_utf8_lossy(&data).into()),
                            _ => Clip::Png(data),
                        };
                        if shared.clipboard_sync.load(Ordering::SeqCst) && shared.note_clip(&clip) {
                            clipboard.set(&clip);
                        }
                    }
                    Some(Incoming::File { part, dest, file }) => {
                        file.sync_all()?;
                        drop(file);
                        std::fs::rename(&part, &dest)?;
                        received.push(dest);
                    }
                    None => bail!("end of unknown transfer {id}"),
                },
            }
        }
    })();
    // Connection gone: drop half-received files.
    for (_, inc) in incoming {
        if let Incoming::File { part, .. } = inc {
            let _ = std::fs::remove_file(part);
        }
    }
    if !received.is_empty() {
        events.received(&received);
    }
    result
}

/// Runs `cmd args…` detached, ignoring failures (notifications etc.).
pub fn spawn_quiet(cmd: &str, args: &[&str]) {
    let _ = std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut c| std::thread::spawn(move || c.wait()));
}

/// "a.txt" or "a.txt und 3 weitere".
pub fn describe(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} und {} weitere", rest.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Channel;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    #[derive(Default)]
    struct MemClipboard(Mutex<Vec<Clip>>);
    impl Clipboard for MemClipboard {
        fn set(&self, clip: &Clip) {
            self.0.lock().unwrap().push(clip.clone());
        }
    }

    #[derive(Default)]
    struct Log(Mutex<Vec<PathBuf>>, Mutex<Vec<String>>);
    impl Events for Log {
        fn sending(&self, _: Option<(&str, u64, u64)>) {}
        fn sent(&self, names: &[String]) {
            self.1.lock().unwrap().extend_from_slice(names);
        }
        fn received(&self, paths: &[PathBuf]) {
            self.0.lock().unwrap().extend_from_slice(paths);
        }
        fn failed(&self, message: &str) {
            panic!("{message}");
        }
    }

    #[test]
    fn safe_dest_rejects_escapes() {
        let dir = Path::new("/nonexistent-tux2mac-test");
        assert!(safe_dest(dir, "../x").is_err());
        assert!(safe_dest(dir, "/etc/passwd").is_err());
        assert!(safe_dest(dir, "").is_err());
        assert_eq!(safe_dest(dir, "a/b.txt").unwrap(), dir.join("a/b.txt"));
    }

    #[test]
    fn clipboard_and_files_both_ways() {
        let tmp = std::env::temp_dir().join(format!("tux2mac-test-{}", std::process::id()));
        let (src, pc_dl, mac_dl) = (tmp.join("src"), tmp.join("pc"), tmp.join("mac"));
        for d in [&src, &pc_dl, &mac_dl] {
            std::fs::create_dir_all(d).unwrap();
        }
        let big: Vec<u8> = (0..CHUNK_SIZE * 3 + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("big.bin"), &big).unwrap();
        std::fs::create_dir_all(src.join("dir/sub")).unwrap();
        std::fs::write(src.join("dir/sub/x.txt"), "x").unwrap();
        std::fs::write(mac_dl.join("big.bin"), "already there").unwrap();

        let key = [3u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let (pc_tx, pc_jobs) = mpsc::channel();
        let (mac_tx, mac_jobs) = mpsc::channel();
        let (pc_clip, mac_clip) = (MemClipboard::default(), MemClipboard::default());
        let (pc_log, mac_log) = (Log::default(), Log::default());
        let (pc_shared, mac_shared) = (Shared::new(true), Shared::new(false));

        std::thread::scope(|s| {
            let mac = s.spawn(|| {
                let (stream, _) = listener.accept().unwrap();
                let (conn, _) = Conn::accept(stream, &key).unwrap();
                let jobs = mac_jobs;
                let _ = run_link(conn, &jobs, &mac_clip, &mac_log, &mac_shared, &mac_dl);
            });
            let pc = s.spawn(|| {
                let conn =
                    Conn::connect(TcpStream::connect(addr).unwrap(), &key, Channel::Data).unwrap();
                let jobs = pc_jobs;
                let _ = run_link(conn, &jobs, &pc_clip, &pc_log, &pc_shared, &pc_dl);
            });

            let wait = |cond: &dyn Fn() -> bool| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !cond() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            let text = || Job::Clip(Clip::Text("hallo mac".into()));
            pc_tx.send(text()).unwrap();
            wait(&|| mac_clip.0.lock().unwrap().len() == 1);
            // Echo suppression: the Mac's clipboard watcher now reports the
            // text it just got; it must not bounce back to the PC.
            mac_tx.send(text()).unwrap();
            mac_tx.send(Job::Clip(Clip::Png(vec![0x89, b'P', b'N', b'G']))).unwrap();
            wait(&|| pc_clip.0.lock().unwrap().len() == 1);
            pc_tx.send(Job::Files(vec![src.join("big.bin"), src.join("dir")])).unwrap();
            // Received files are reported once the sender's next ping says
            // the batch is over.
            wait(&|| mac_log.0.lock().unwrap().len() == 2);
            drop(pc_tx);
            drop(mac_tx);
            pc.join().unwrap();
            mac.join().unwrap();
        });

        assert_eq!(
            *mac_clip.0.lock().unwrap(),
            vec![Clip::Text("hallo mac".into())]
        );
        assert_eq!(
            *pc_clip.0.lock().unwrap(),
            vec![Clip::Png(vec![0x89, b'P', b'N', b'G'])]
        );
        assert_eq!(std::fs::read(mac_dl.join("big (1).bin")).unwrap(), big);
        assert_eq!(
            std::fs::read_to_string(mac_dl.join("dir/sub/x.txt")).unwrap(),
            "x"
        );
        assert_eq!(
            *pc_log.1.lock().unwrap(),
            vec!["big.bin".to_string(), "dir".to_string()]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
