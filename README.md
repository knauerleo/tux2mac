# netkvm

Use this Linux PC's keyboard and mouse on a Mac over the network. A hotkey
(default `Ctrl+Alt+M`) switches between the two machines. The clipboard
(text and images) is synced both ways, and files can be sent to the Mac.

- **PC (`netkvm send`)**: reads keyboards and mice via evdev. While the Mac
  has focus, it grabs them exclusively (`EVIOCGRAB`) so Hyprland sees nothing,
  and forwards the raw events. It waits until every key is released before
  each switch, so neither side ends up with stuck keys.
- **Mac (`netkvm recv`)**: injects the events with `CGEventPost`.
- **Clipboard & files**: a second connection (so a big file never delays
  input) syncs the clipboard both ways (text, PNG; Wayland via wl-clipboard,
  macOS via NSPasteboard) and carries files and folders, which land in the
  Mac's `~/Downloads`. Clipboard contents that password managers mark as
  secret are never synced.
- **Network**: TCP on port 24801, encrypted and authenticated with Noise
  (`NNpsk0`, shared 32-byte key). Typed passwords never cross the LAN in
  plain text.

## Setup

```sh
# PC: build and create the shared key
cargo build --release
mkdir -p ~/.config/netkvm
target/release/netkvm keygen > ~/.config/netkvm/key
chmod 600 ~/.config/netkvm/key

# PC: read access to /dev/input (log out and back in afterwards)
sudo usermod -aG input $USER
```

On the Mac (needs Rust: `curl https://sh.rustup.rs -sSf | sh`):

```sh
cargo build --release
mkdir -p ~/.config/netkvm   # copy the same key file here, chmod 600
target/release/netkvm recv
```

To run it in the background at login, install it as a LaunchAgent:

```sh
mkdir -p ~/.local/bin && cp target/release/netkvm ~/.local/bin/
sed "s/YOUR_USER/$USER/" mac/de.leo.netkvm.plist > ~/Library/LaunchAgents/de.leo.netkvm.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/de.leo.netkvm.plist
```

On first start, macOS asks for **Accessibility** permission (System Settings
→ Privacy & Security → Accessibility). Turn it on for `netkvm`, then
restart it: `launchctl kickstart -k gui/$(id -u)/de.leo.netkvm`. Without
the permission, events are silently dropped (see `/tmp/netkvm.log`). Every
rebuild changes the binary's signature, so the permission has to be
granted again after updating.

Then on the PC:

```sh
target/release/netkvm send my-mac.local
```

Replace `my-mac.local` with your Mac's hostname or IP address.

Or run it as a user service (set the same address in
`linux/netkvm.service` first; needs the `input` group in your login
session, i.e. after logging out and back in):

```sh
cp target/release/netkvm ~/.local/bin/
cp linux/netkvm.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now netkvm   # or just `start` it from the bar widget
```

`netkvm send-file PATH…` sends files or folders to the Mac,
`netkvm clipboard on|off|toggle` switches clipboard sync, and
`netkvm toggle` switches like the hotkey, via the control socket
`$XDG_RUNTIME_DIR/netkvm.sock`. The sender writes its state to
`$XDG_RUNTIME_DIR/netkvm.json`.

### Omarchy bar widget

`linux/omarchy-widget/` → `~/.config/omarchy/plugins/leo.netkvm/`, then add
`{ "id": "leo.netkvm" }` to the bar in `~/.config/omarchy/shell.json`.
Keyboard icon = input on the PC, apple = input on the Mac, upload arrow =
file transfer running, dimmed = not connected or not running. Left click
switches (or starts the service). Right click opens a menu: send files
(file picker, needs zenity), clipboard sync on/off, start/stop. Files
dragged onto the icon are sent to the Mac.

To test without a Mac: `netkvm recv --dry-run` prints the received events.

## Options

| `recv` flag        | Effect                                                   |
|--------------------|----------------------------------------------------------|
| `--speed 1.5`      | Mouse speed multiplier                                   |
| `--scroll-speed 3` | Lines per wheel notch                                    |
| `--invert-scroll`  | "Natural" scroll direction                               |
| `--swap-iso`       | Swap the `^` and `<>` keys if they come out swapped      |
| `--swap-alt-cmd`   | Alt → ⌘, Super → ⌥ (Mac positions) instead of Super → ⌘ |

`send --hotkey LEFTCTRL+LEFTALT+M` sets the switch combination (evdev key
names, with or without the `KEY_` prefix).

## Escape hatches

- The hotkey works even when the Mac is unreachable: the PC takes its input
  back.
- If a key-up gets lost and a switch can't complete, it is forced (or
  cancelled) after 1.5 s.
- If the connection drops, the PC releases the grab immediately. On the Mac,
  everything still held is released after 6 s without a ping.

## Not yet supported

Switching at the screen edge, sending files from the Mac to the PC (the
protocol supports it, there's no Mac UI yet), media and volume keys, and
hot-plugging devices (restart `send` after plugging one in).

## License

MIT, see [LICENSE](LICENSE).
