# tux2mac

Use this Linux PC's keyboard and mouse on a Mac over the network. A hotkey
(default `Ctrl+Alt+M`) switches between the two machines. The clipboard
(text and images) is synced both ways, and files can be sent to the Mac.

- **PC (`tux2mac send`)**: reads keyboards and mice via evdev. While the Mac
  has focus, it grabs them exclusively (`EVIOCGRAB`) so Hyprland sees nothing,
  and forwards the raw events. It waits until every key is released before
  each switch, so neither side ends up with stuck keys.
- **Mac (`tux2mac recv`)**: injects the events with `CGEventPost`.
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
mkdir -p ~/.config/tux2mac
target/release/tux2mac keygen > ~/.config/tux2mac/key
chmod 600 ~/.config/tux2mac/key

# PC: read access to /dev/input (log out and back in afterwards)
sudo usermod -aG input $USER
```

On the Mac (needs Rust: `curl https://sh.rustup.rs -sSf | sh`):

```sh
cargo build --release
mkdir -p ~/.config/tux2mac   # copy the same key file here, chmod 600
target/release/tux2mac recv
```

To run it in the background at login, install it as a LaunchAgent:

```sh
mkdir -p ~/.local/bin && cp target/release/tux2mac ~/.local/bin/
sed "s/YOUR_USER/$USER/" mac/de.leo.tux2mac.plist > ~/Library/LaunchAgents/de.leo.tux2mac.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/de.leo.tux2mac.plist
```

On first start, macOS asks for **Accessibility** permission (System Settings
→ Privacy & Security → Accessibility). Turn it on for `tux2mac`, then
restart it: `launchctl kickstart -k gui/$(id -u)/de.leo.tux2mac`. Without
the permission, events are silently dropped (see `/tmp/tux2mac.log`). Every
rebuild changes the binary's signature, so the permission has to be
granted again after updating.

Then on the PC:

```sh
target/release/tux2mac send my-mac.local
```

Replace `my-mac.local` with your Mac's hostname or IP address.

Or run it as a user service (set the same address in
`linux/tux2mac.service` first; needs the `input` group in your login
session, i.e. after logging out and back in):

```sh
cp target/release/tux2mac ~/.local/bin/
cp linux/tux2mac.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now tux2mac   # or just `start` it from the bar widget
```

`tux2mac send-file PATH…` sends files or folders to the Mac,
`tux2mac clipboard on|off|toggle` switches clipboard sync, and
`tux2mac toggle` switches like the hotkey, via the control socket
`$XDG_RUNTIME_DIR/tux2mac.sock`. The sender writes its state to
`$XDG_RUNTIME_DIR/tux2mac.json`.

### Omarchy bar widget

`linux/omarchy-widget/` → `~/.config/omarchy/plugins/leo.tux2mac/`, then add
`{ "id": "leo.tux2mac" }` to the bar in `~/.config/omarchy/shell.json`.
Keyboard icon = input on the PC, apple = input on the Mac, upload arrow =
file transfer running, dimmed = not connected or not running. Left click
switches (or starts the service). Right click opens a menu: send files
(file picker, needs zenity), clipboard sync on/off, start/stop. Files
dragged onto the icon are sent to the Mac.

To test without a Mac: `tux2mac recv --dry-run` prints the received events.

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
