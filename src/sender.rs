//! Linux side: reads keyboards and mice via evdev and, while the Mac has
//! focus, grabs them exclusively and forwards their events.

use crate::proto::{Conn, Msg};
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
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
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
    /// Switch requested via the control socket (`netkvm toggle`).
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

fn connector_thread(host: String, port: u16, psk: [u8; 32], tx: Sender<Event>) {
    loop {
        let result = (|| -> Result<Conn> {
            let mut last_err = None;
            let mut stream = None;
            // Try every address: the name may resolve to IPv6 first.
            for addr in (host.as_str(), port).to_socket_addrs()? {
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
            stream.set_write_timeout(Some(Duration::from_secs(1)))?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            Conn::connect(stream, &psk)
        })();
        match result {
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

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// The bar widget watches this file.
fn status_path() -> PathBuf {
    runtime_dir().join("netkvm.json")
}

pub fn control_socket_path() -> PathBuf {
    runtime_dir().join("netkvm.sock")
}

/// Asks the running sender to switch, like the hotkey does.
pub fn send_toggle() -> Result<()> {
    let mut s = UnixStream::connect(control_socket_path())
        .map_err(|e| anyhow::anyhow!("netkvm send is not running ({e})"))?;
    s.write_all(b"toggle\n")?;
    Ok(())
}

fn control_thread(listener: UnixListener, tx: Sender<Event>) {
    for stream in listener.incoming().flatten() {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            match line.trim() {
                "toggle" => {
                    if tx.send(Event::Toggle).is_err() {
                        return;
                    }
                }
                other => eprintln!("control: unknown command {other:?}"),
            }
        }
    }
}

struct Status {
    host: String,
    last: Option<(bool, bool)>,
}

impl Status {
    fn new(host: String) -> Status {
        Status { host, last: None }
    }

    /// Writes the status file atomically, only when something changed.
    fn publish(&mut self, connected: bool, mode: Mode) {
        let remote = matches!(mode, Mode::Remote | Mode::ToRemote);
        if self.last == Some((connected, remote)) {
            return;
        }
        self.last = Some((connected, remote));
        let host = self.host.replace('\\', "\\\\").replace('"', "\\\"");
        let json = format!(
            "{{\"host\":\"{host}\",\"connected\":{connected},\"remote\":{remote},\"pid\":{}}}\n",
            std::process::id()
        );
        let tmp = status_path().with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, status_path())) {
            eprintln!("writing {}: {e}", status_path().display());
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

    let mut status = Status::new(opts.host.clone());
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

    status.publish(false, mode);
    install_cleanup();
    {
        let tx = tx.clone();
        let listener = UnixListener::bind(control_socket_path())
            .or_else(|_| {
                // Left over from a crash, or another instance is running.
                if UnixStream::connect(control_socket_path()).is_ok() {
                    bail!("netkvm send is already running");
                }
                std::fs::remove_file(control_socket_path())?;
                Ok(UnixListener::bind(control_socket_path())?)
            })?;
        std::thread::spawn(move || control_thread(listener, tx));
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

        status.publish(conn.is_some(), mode);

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
            status.publish(false, mode);
            spawn_connector();
        }
    }
}
