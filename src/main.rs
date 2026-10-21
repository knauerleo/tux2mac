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

fn default_key_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("netkvm").join("key")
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
        Cmd::Toggle => sender::send_toggle()?,
        #[cfg(not(target_os = "linux"))]
        Cmd::Toggle => anyhow::bail!("only implemented on Linux"),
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
            if dry_run {
                receiver::run(&bind, &psk, &mut receiver::PrintSink)?;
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
                receiver::run(&bind, &psk, &mut sink)?;
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (speed, scroll_speed, invert_scroll, swap_iso, swap_alt_cmd);
                anyhow::bail!("injecting input is only implemented on macOS; use --dry-run");
            }
        }
    }
    Ok(())
}
