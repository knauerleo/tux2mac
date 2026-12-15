#[cfg(target_os = "linux")]
mod clip_linux;
#[cfg(target_os = "macos")]
mod clip_mac;
mod data;
mod keymap;
#[cfg(target_os = "macos")]
mod macos;
mod proto;
mod receiver;
#[cfg(target_os = "linux")]
mod sender;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const DEFAULT_PORT: u16 = 24801;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print a new random shared key (put it in the key file on both machines).
    Keygen,
    /// Share this PC's keyboard and mouse (Linux).
    Send {
        /// Hostname or IP of the receiving Mac.
        host: String,
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        #[arg(long, default_value_os_t = default_key_path())]
        key: PathBuf,
        /// Key combination that switches between PC and Mac.
        #[arg(long, default_value = "LEFTCTRL+LEFTALT+M")]
        hotkey: String,
    },
    /// Switch the running sender between PC and Mac (like the hotkey).
    Toggle,
    /// Send files or folders to the Mac (into its Downloads folder).
    SendFile {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Turn clipboard sync on, off, or toggle it.
    Clipboard {
        #[arg(value_parser = ["on", "off", "toggle"])]
        state: String,
    },
    /// Receive keyboard and mouse input (macOS; elsewhere only --dry-run).
    Recv {
        #[arg(long, default_value_t = format!("[::]:{DEFAULT_PORT}"))]
        bind: String,
        #[arg(long, default_value_os_t = default_key_path())]
        key: PathBuf,
        /// Only print received events.
        #[arg(long)]
        dry_run: bool,
        /// Mouse speed multiplier.
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        /// Lines scrolled per wheel notch.
        #[arg(long, default_value_t = 3.0)]
        scroll_speed: f64,
        /// Invert scroll direction ("natural" scrolling).
        #[arg(long)]
        invert_scroll: bool,
        /// Swap the ^ key and the <> key.
        #[arg(long)]
        swap_iso: bool,
        /// Alt → Command, Super → Option (instead of Super → Command).
        #[arg(long)]
        swap_alt_cmd: bool,
    },
}

#[cfg(target_os = "macos")]
fn platform_clipboard(jobs: std::sync::mpsc::Sender<data::Job>) -> Arc<dyn data::Clipboard> {
    let c = clip_mac::MacClipboard::new();
    c.watch(jobs);
    Arc::new(c)
}

#[cfg(not(target_os = "macos"))]
fn platform_clipboard(_: std::sync::mpsc::Sender<data::Job>) -> Arc<dyn data::Clipboard> {
    Arc::new(receiver::PrintClipboard)
}

fn default_key_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("tux2mac").join("key")
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Keygen => println!("{}", proto::generate_key()?),
        #[cfg(target_os = "linux")]
        Cmd::Send { host, port, key, hotkey } => sender::run(sender::Options {
            host,
            port,
            psk: proto::load_key(&key)?,
            hotkey: sender::parse_hotkey(&hotkey)?,
        })?,
        #[cfg(target_os = "linux")]
        Cmd::Toggle => sender::control(&["toggle".into()])?,
        #[cfg(target_os = "linux")]
        Cmd::SendFile { paths } => {
            let mut lines = Vec::new();
            for p in paths {
                let abs = std::fs::canonicalize(&p)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
                lines.push(format!("send {}", abs.display()));
            }
            sender::control(&lines)?
        }
        #[cfg(target_os = "linux")]
        Cmd::Clipboard { state } => sender::control(&[format!("clipboard {state}")])?,
        #[cfg(not(target_os = "linux"))]
        Cmd::Toggle | Cmd::SendFile { .. } | Cmd::Clipboard { .. } => {
            anyhow::bail!("only implemented on Linux")
        }
        #[cfg(not(target_os = "linux"))]
        Cmd::Send { .. } => anyhow::bail!("sending is only implemented on Linux"),
        Cmd::Recv {
            bind,
            key,
            dry_run,
            speed,
            scroll_speed,
            invert_scroll,
            swap_iso,
            swap_alt_cmd,
        } => {
            let psk = proto::load_key(&key)?;
            // Local clipboard changes; kept alive here even without a watcher.
            let (job_tx, job_rx) = std::sync::mpsc::channel();
            let clipboard: Arc<dyn data::Clipboard> = if dry_run {
                Arc::new(receiver::PrintClipboard)
            } else {
                platform_clipboard(job_tx.clone())
            };
            let data = Arc::new(receiver::DataSide {
                clipboard,
                jobs: Mutex::new(job_rx),
                shared: data::Shared::new(false),
                dest_dir: receiver::default_dest_dir(),
            });
            if dry_run {
                receiver::run(&bind, &psk, &mut receiver::PrintSink, data)?;
                return Ok(());
            }
            #[cfg(target_os = "macos")]
            {
                let mut sink = macos::MacSink::new(macos::Options {
                    speed,
                    scroll_speed,
                    invert_scroll,
                    keymap: keymap::KeymapOptions { swap_iso, swap_alt_cmd },
                })?;
                receiver::run(&bind, &psk, &mut sink, data)?;
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (data, job_tx);
                let _ = (speed, scroll_speed, invert_scroll, swap_iso, swap_alt_cmd);
                anyhow::bail!("injecting input is only implemented on macOS; use --dry-run");
            }
        }
    }
    Ok(())
}
