//! Linux side: reads keyboards and mice via evdev and, while the Mac has
//! focus, grabs them exclusively and forwards their events.

use crate::clip_linux::{self, WaylandClipboard};
use crate::data::{self, Events, Job, Shared};
use crate::proto::{Channel, Conn, Msg};
use anyhow::{Result, bail};
use evdev::{Device, KeyCode, RelativeAxisCode};
use std::collections::BTreeSet;
use std::net::{TcpStream, ToSocketAddrs};
use std::ffi::CString;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const SYN_REPORT: u16 = 0;
// BTN_MISC up to KEY_OK: mouse, joystick and gamepad buttons.
const BTN_FIRST: u16 = 0x100;
const BTN_END: u16 = 0x160;
const PING_INTERVAL: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_secs(3);
/// How long a switch may wait for all keys to be released.
const SWITCH_TIMEOUT: Duration = Duration::from_millis(1500);
// _IOW('E', 0x90, int)
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;

pub struct Options {
    pub host: String,
    pub port: u16,
    pub psk: [u8; 32],
    pub hotkey: Vec<u16>,
}

enum Event {
    /// One SYN_REPORT worth of events from a device.
    Input(Vec<Msg>),
    DeviceGone(String),
    Connected(Conn),
    /// Switch requested via the control socket (`tux2mac toggle`).
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Local,
    /// Hotkey hit; waiting for all keys to be released before grabbing,
    /// so the compositor never misses a key-up.
    ToRemote,
    Remote,
    /// Hotkey hit while remote; waiting for release before ungrabbing.
    ToLocal,
}

pub fn parse_hotkey(spec: &str) -> Result<Vec<u16>> {
    spec.split('+')
        .map(|name| {
            let name = name.trim().to_ascii_uppercase();
            let full = if name.starts_with("KEY_") {
                name
            } else {
                format!("KEY_{name}")
            };
            full.parse::<KeyCode>()
                .map(|k| k.code())
                .map_err(|_| anyhow::anyhow!("unknown key name {full:?}"))
        })
        .collect()
}

fn is_keyboard(dev: &Device) -> bool {
    dev.supported_keys()
        .is_some_and(|k| k.contains(KeyCode::KEY_A) && k.contains(KeyCode::KEY_Z))
}

fn is_mouse(dev: &Device) -> bool {
    dev.supported_relative_axes()
        .is_some_and(|r| r.contains(RelativeAxisCode::REL_X))
        && dev
            .supported_keys()
            .is_some_and(|k| k.contains(KeyCode::BTN_LEFT))
}

fn set_grab(fd: RawFd, on: bool) -> std::io::Result<()> {
    let arg: libc::c_int = on as libc::c_int;
    // The grab belongs to the open file description, so it is fine to
    // toggle it here while the reader thread blocks on the same fd.
    if unsafe { libc::ioctl(fd, EVIOCGRAB as _, arg) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Turns raw evdev events into messages, one batch per SYN_REPORT.
/// Motion within a report is coalesced.
fn reader_thread(mut dev: Device, name: String, tx: Sender<Event>) {
    let hires = dev
        .supported_relative_axes()
        .is_some_and(|r| r.contains(RelativeAxisCode::REL_WHEEL_HI_RES));
    let (mut dx, mut dy, mut sv, mut sh) = (0i32, 0i32, 0i32, 0i32);
    let mut batch = Vec::new();
    loop {
        let events = match dev.fetch_events() {
            Ok(ev) => ev,
            Err(e) => {
                eprintln!("{name}: {e}");
                let _ = tx.send(Event::DeviceGone(name));
                return;
            }
        };
        for ev in events {
            let (ty, code, value) = (ev.event_type().0, ev.code(), ev.value());
            match ty {
                EV_KEY if (BTN_FIRST..BTN_END).contains(&code) => {
                    // Mouse buttons; repeats don't exist for them.
                    if value != 2 {
                        batch.push(Msg::Button {
                            code,
                            pressed: value != 0,
                        });
                    }
                }
                EV_KEY => batch.push(Msg::Key {
                    code,
                    state: value.clamp(0, 2) as u8,
                }),
                EV_REL => match RelativeAxisCode(code) {
                    RelativeAxisCode::REL_X => dx += value,
                    RelativeAxisCode::REL_Y => dy += value,
                    RelativeAxisCode::REL_WHEEL_HI_RES => sv += value,
                    RelativeAxisCode::REL_HWHEEL_HI_RES => sh += value,
                    RelativeAxisCode::REL_WHEEL if !hires => sv += value * 120,
                    RelativeAxisCode::REL_HWHEEL if !hires => sh += value * 120,
                    _ => {}
                },
                EV_SYN if code == SYN_REPORT => {
                    if dx != 0 || dy != 0 {
                        batch.insert(0, Msg::Motion { dx, dy });
                    }
                    if sv != 0 || sh != 0 {
                        batch.push(Msg::Scroll { v: sv, h: sh });
                    }
                    (dx, dy, sv, sh) = (0, 0, 0, 0);
                    if !batch.is_empty()
                        && tx.send(Event::Input(std::mem::take(&mut batch))).is_err()
                    {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

fn dial(host: &str, port: u16, psk: &[u8; 32], channel: Channel) -> Result<Conn> {
    let mut last_err = None;
    let mut stream = None;
    // Try every address: the name may resolve to IPv6 first.
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = match (stream, last_err) {
        (Some(s), _) => s,
        (None, Some(e)) => return Err(e.into()),
        (None, None) => bail!("host did not resolve"),
    };
    // Input stays snappy: a stalled network must not block the event loop.
    // Data transfers may legitimately take longer per write.
    let write_timeout = match channel {
        Channel::Input => 1,
        Channel::Data => 10,
    };
    stream.set_write_timeout(Some(Duration::from_secs(write_timeout)))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    Conn::connect(stream, psk, channel)
}

fn connector_thread(host: String, port: u16, psk: [u8; 32], tx: Sender<Event>) {
    loop {
        match dial(&host, port, &psk, Channel::Input) {
            Ok(conn) => {
                println!("connected to {host}:{port}");
                let _ = tx.send(Event::Connected(conn));
                return;
            }
            Err(e) => {
                eprintln!("connect to {host}:{port}: {e:#}");
                std::thread::sleep(RECONNECT_DELAY);
            }
        }
    }
}

/// Keeps the data channel (clipboard, files) connected.
fn data_thread(
    host: String,
    port: u16,
    psk: [u8; 32],
    jobs: Receiver<Job>,
    shared: Arc<Shared>,
    events: SenderEvents,
) {
    loop {
        match dial(&host, port, &psk, Channel::Data) {
            Ok(conn) => {
                let r = data::run_link(
                    conn,
                    &jobs,
                    &WaylandClipboard,
                    &events,
                    &shared,
                    &data::downloads_dir(),
                );
                match r {
                    Ok(()) => return,
                    Err(e) => eprintln!("data channel: {e:#}"),
                }
            }
            // The input connector already logs unreachable hosts.
            Err(_) => {}
        }
        std::thread::sleep(RECONNECT_DELAY);
    }
}

/// Status updates and notifications for the data channel.
struct SenderEvents {
    status: Arc<Mutex<Status>>,
}

fn notify(urgency: &str, title: &str, body: &str) {
    data::spawn_quiet("notify-send", &["-a", "tux2mac", "-u", urgency, title, body]);
}

impl Events for SenderEvents {
    fn link(&self, up: bool) {
        let mut st = self.status.lock().unwrap();
        st.data_connected = up;
        if !up {
            st.transfer = None;
        }
        st.publish();
    }

    fn sending(&self, progress: Option<(&str, u64, u64)>) {
        let mut st = self.status.lock().unwrap();
        st.transfer = progress.map(|(n, d, t)| (n.to_string(), d, t));
        st.publish();
    }

    fn sent(&self, names: &[String]) {
        notify("normal", "An den Mac gesendet", &data::describe(names));
    }

    fn received(&self, paths: &[PathBuf]) {
        let names: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .collect();
        notify("normal", "Vom Mac empfangen (Downloads)", &data::describe(&names));
    }

    fn failed(&self, message: &str) {
        notify("critical", "tux2mac: Senden fehlgeschlagen", message);
    }
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// The bar widget watches this file.
fn status_path() -> PathBuf {
    runtime_dir().join("tux2mac.json")
}

pub fn control_socket_path() -> PathBuf {
    runtime_dir().join("tux2mac.sock")
}

/// Sends commands to the running sender and prints its answer.
pub fn control(lines: &[String]) -> Result<()> {
    let mut s = UnixStream::connect(control_socket_path())
        .map_err(|e| anyhow::anyhow!("tux2mac send is not running ({e})"))?;
    for line in lines {
        writeln!(s, "{line}")?;
    }
    s.shutdown(std::net::Shutdown::Write)?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply)?;
    match reply.trim() {
        "ok" => Ok(()),
        "" => bail!("no answer from tux2mac send"),
        err => bail!("{}", err.trim_start_matches("error: ")),
    }
}

struct Control {
    tx: Sender<Event>,
    jobs: Sender<Job>,
    shared: Arc<Shared>,
    status: Arc<Mutex<Status>>,
}

impl Control {
    fn handle(&self, lines: Vec<String>) -> Result<()> {
        let mut files = Vec::new();
        for line in &lines {
            let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
            match cmd {
                "toggle" => self.tx.send(Event::Toggle)?,
                "send" => files.push(PathBuf::from(arg)),
                "clipboard" => {
                    let on = match arg {
                        "on" => true,
                        "off" => false,
                        "toggle" => !self.shared.clipboard_sync.load(Ordering::SeqCst),
                        _ => bail!("clipboard on|off|toggle"),
                    };
                    self.shared.clipboard_sync.store(on, Ordering::SeqCst);
                    self.jobs.send(Job::ClipboardSync(on))?;
                    let mut st = self.status.lock().unwrap();
                    st.clipboard = on;
                    st.publish();
                }
                other => bail!("unknown command {other:?}"),
            }
        }
        if !files.is_empty() {
            if !self.shared.connected.load(Ordering::SeqCst) {
                bail!("nicht mit dem Mac verbunden");
            }
            self.jobs.send(Job::Files(files))?;
        }
        Ok(())
    }
}

fn control_thread(listener: UnixListener, control: Control) {
    for mut stream in listener.incoming().flatten() {
        let lines: Vec<String> = match stream.try_clone() {
            Ok(r) => BufReader::new(r).lines().map_while(Result::ok).collect(),
            Err(_) => continue,
        };
        let reply = match control.handle(lines) {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("error: {e:#}"),
        };
        let _ = writeln!(stream, "{reply}");
    }
}

struct Status {
    host: String,
    connected: bool,
    remote: bool,
    data_connected: bool,
    clipboard: bool,
    /// Outgoing transfer: label, bytes done, bytes total.
    transfer: Option<(String, u64, u64)>,
    last: String,
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Status {
    fn new(host: String) -> Status {
        Status {
            host,
            connected: false,
            remote: false,
            data_connected: false,
            clipboard: true,
            transfer: None,
            last: String::new(),
        }
    }

    fn set_input(&mut self, connected: bool, mode: Mode) {
        self.connected = connected;
        self.remote = matches!(mode, Mode::Remote | Mode::ToRemote);
        self.publish();
    }

    /// Writes the status file atomically, only when something changed.
    fn publish(&mut self) {
        let transfer = match &self.transfer {
            Some((name, done, total)) => format!(
                "{{\"name\":{},\"done\":{done},\"total\":{total}}}",
                json_str(name)
            ),
            None => "null".into(),
        };
        let json = format!(
            "{{\"host\":{},\"connected\":{},\"remote\":{},\"data\":{},\"clipboard\":{},\"transfer\":{transfer},\"pid\":{}}}\n",
            json_str(&self.host),
            self.connected,
            self.remote,
            self.data_connected,
            self.clipboard,
            std::process::id()
        );
        if json == self.last {
            return;
        }
        let tmp = status_path().with_extension("json.tmp");
        match std::fs::write(&tmp, &json).and_then(|_| std::fs::rename(&tmp, status_path())) {
            Ok(()) => self.last = json,
            Err(e) => eprintln!("writing {}: {e}", status_path().display()),
        }
    }
}

static CLEANUP_PATHS: OnceLock<[CString; 2]> = OnceLock::new();

extern "C" fn cleanup_and_exit(_sig: libc::c_int) {
    // Only async-signal-safe calls here. The kernel drops our grabs on exit.
    if let Some(paths) = CLEANUP_PATHS.get() {
        for p in paths {
            unsafe { libc::unlink(p.as_ptr()) };
        }
    }
    unsafe { libc::_exit(0) };
}

/// Removes the status file and control socket on Ctrl+C / SIGTERM, so the
/// widget doesn't show a sender that is gone.
fn install_cleanup() {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: PathBuf| CString::new(p.as_os_str().as_bytes()).unwrap();
    let _ = CLEANUP_PATHS.set([c(status_path()), c(control_socket_path())]);
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, cleanup_and_exit as *const () as libc::sighandler_t) };
    }
}

pub fn run(opts: Options) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut fds = Vec::new();
    for (path, dev) in evdev::enumerate() {
        if !(is_keyboard(&dev) || is_mouse(&dev)) {
            continue;
        }
        let name = format!("{} ({})", dev.name().unwrap_or("?"), path.display());
        println!("using {name}");
        fds.push(dev.as_raw_fd());
        let tx = tx.clone();
        std::thread::spawn(move || reader_thread(dev, name, tx));
    }
    if fds.is_empty() {
        bail!("no keyboard or mouse readable in /dev/input (is your user in the 'input' group?)");
    }

    let status = Arc::new(Mutex::new(Status::new(opts.host.clone())));
    let shared = Shared::new(true);
    let (job_tx, job_rx) = mpsc::channel();
    clip_linux::watch(job_tx.clone());
    {
        let (host, port, psk) = (opts.host.clone(), opts.port, opts.psk);
        let (shared, events) = (shared.clone(), SenderEvents { status: status.clone() });
        std::thread::spawn(move || data_thread(host, port, psk, job_rx, shared, events));
    }
    let spawn_connector = {
        let tx = tx.clone();
        move || {
            let (host, port, psk, tx) = (opts.host.clone(), opts.port, opts.psk, tx.clone());
            std::thread::spawn(move || connector_thread(host, port, psk, tx));
        }
    };
    spawn_connector();

    let mut conn: Option<Conn> = None;
    let mut mode = Mode::Local;
    // Keys and buttons currently held on any device.
    let mut held: BTreeSet<u16> = BTreeSet::new();
    let mut last_send = Instant::now();
    let mut switch_started = Instant::now();
    let grab_all = |on: bool| {
        for &fd in &fds {
            if let Err(e) = set_grab(fd, on) {
                eprintln!("grab({on}) failed: {e}");
            }
        }
    };

    status.lock().unwrap().set_input(false, mode);
    install_cleanup();
    {
        let tx = tx.clone();
        let listener = UnixListener::bind(control_socket_path())
            .or_else(|_| {
                // Left over from a crash, or another instance is running.
                if UnixStream::connect(control_socket_path()).is_ok() {
                    bail!("tux2mac send is already running");
                }
                std::fs::remove_file(control_socket_path())?;
                Ok(UnixListener::bind(control_socket_path())?)
            })?;
        let control = Control { tx, jobs: job_tx, shared, status: status.clone() };
        std::thread::spawn(move || control_thread(listener, control));
    }

    println!("hotkey toggles between this PC and the Mac");
    loop {
        let event = match rx.recv_timeout(PING_INTERVAL) {
            Ok(ev) => Some(ev),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => bail!("all input devices gone"),
        };

        let mut out = Vec::new();
        let mut toggle = false;
        match event {
            Some(Event::Connected(c)) => conn = Some(c),
            Some(Event::Toggle) => toggle = true,
            Some(Event::DeviceGone(name)) => eprintln!("lost device {name}"),
            Some(Event::Input(batch)) => {
                let mut hotkey_hit = false;
                for msg in &batch {
                    match *msg {
                        Msg::Key { code, state: 1 } => {
                            held.insert(code);
                            hotkey_hit |= opts.hotkey.contains(&code)
                                && opts.hotkey.iter().all(|k| held.contains(k));
                        }
                        Msg::Key { code, state: 0 }
                        | Msg::Button {
                            code,
                            pressed: false,
                        } => {
                            held.remove(&code);
                        }
                        Msg::Button {
                            code,
                            pressed: true,
                        } => {
                            held.insert(code);
                        }
                        _ => {}
                    }
                }
                if mode == Mode::Remote && !hotkey_hit {
                    out.extend(batch);
                }
                toggle = hotkey_hit;
            }
            None => {}
        }

        if toggle {
            match mode {
                Mode::Local if conn.is_some() => {
                    println!("-> Mac");
                    mode = Mode::ToRemote;
                    switch_started = Instant::now();
                }
                Mode::Local => eprintln!("switch ignored: not connected"),
                Mode::Remote => {
                    println!("-> PC");
                    out.push(Msg::Leave);
                    mode = Mode::ToLocal;
                    switch_started = Instant::now();
                }
                Mode::ToRemote | Mode::ToLocal => {}
            }
        }

        if held.is_empty() {
            match mode {
                Mode::ToRemote => {
                    grab_all(true);
                    out.push(Msg::Enter);
                    mode = Mode::Remote;
                }
                Mode::ToLocal => {
                    grab_all(false);
                    mode = Mode::Local;
                }
                _ => {}
            }
        } else if switch_started.elapsed() >= SWITCH_TIMEOUT {
            // Our idea of which keys are held is off (missed key-up?).
            match mode {
                Mode::ToRemote => {
                    eprintln!("switch cancelled: keys still held {held:?}");
                    mode = Mode::Local;
                    held.clear();
                }
                Mode::ToLocal => {
                    grab_all(false);
                    mode = Mode::Local;
                    held.clear();
                }
                _ => {}
            }
        }

        status.lock().unwrap().set_input(conn.is_some(), mode);

        if out.is_empty() && last_send.elapsed() >= PING_INTERVAL {
            out.push(Msg::Ping);
        }
        if out.is_empty() {
            continue;
        }
        let Some(c) = conn.as_mut() else { continue };
        last_send = Instant::now();
        if let Err(e) = c.send(&out) {
            eprintln!("connection lost: {e:#}");
            conn = None;
            if mode != Mode::Local {
                // Never leave the PC without a keyboard.
                grab_all(false);
                mode = Mode::Local;
                println!("-> PC (connection lost)");
            }
            status.lock().unwrap().set_input(false, mode);
            spawn_connector();
        }
    }
}
