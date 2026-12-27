# ipclip

Copy on one device, paste on your others.

ipclip runs in the background on each of your Macs. When you copy text, an image or files, it sends
them directly to your paired devices, without a server in between. Devices that were asleep or
offline catch up when they return. You can also send any file or folder by hand.

- [Install](#install)
- [Set up](#set-up)
- [Send files and folders by hand](#send-files-and-folders-by-hand)
- [Commands](#commands)
- [Settings](#settings)
- [What is synced](#what-is-synced)
- [Security](#security)
- [Troubleshooting](#troubleshooting)
- [Uninstall](#uninstall)

## Install

ipclip needs macOS and, to build it, [Rust](https://rustup.rs) 1.90 or newer.

```sh
cargo install --path . --locked
```

This puts `ipclip` in `~/.cargo/bin`. Install it on every device you want to use.

To complete commands with the Tab key, add this to `~/.zshrc`, after `compinit`:

```sh
source <(ipclip completions zsh)
```

`bash`, `fish`, `elvish` and `powershell` work too.

## Set up

Run this on each device and answer the questions:

```sh
ipclip setup
```

It asks for the device's name, how others can reach it, whether to encrypt, and whether to start at
login. On the last question, let the first device show a pairing code. On the second device, say
that the other one already shows a code, and type it in.

You can do the same without `setup`:

```sh
ipclip start                             # on both
ipclip pair                              # on the first: shows a code
ipclip pair 192.168.1.20 1234-5678       # on the second: uses it
```

A code works once, for 5 minutes, while `ipclip pair` is open.

The first time you copy files from a folder like Desktop, macOS asks whether ipclip may read it.
Allow it, then copy the files again.

## Send files and folders by hand

`ipclip send` can send anything, of any size, to a paired device that is running `ipclip receive`.
Both clipboards stay as they are.

```sh
ipclip receive ./output                  # on the receiving device
ipclip send work-mac ./dir photo.jpg     # on the sending device
```

This creates `output/dir` and `output/photo.jpg`. Existing files are never replaced: a second `dir`
becomes `dir (2)`.

| Sending | |
|---|---|
| `ipclip send work-mac` | Sends what is on the clipboard |
| `ipclip send work-mac --text "hello"` | Sends text. It is saved as `text.txt` |

| Receiving | |
|---|---|
| `ipclip receive ./output --once` | Stops after one transfer, instead of at Ctrl+C |
| `ipclip receive ./output --from laptop` | Only accepts items from `laptop` |
| `ipclip receive --clipboard` | Puts items on the clipboard. The limit for copied items applies |
| `ipclip receive ./output --clipboard` | Saves files in the folder and also puts them on the clipboard. Text and images only go to the clipboard |

A transfer that breaks off leaves nothing behind and has to be started again.

## Commands

| Command | What it does |
|---|---|
| `setup` | Sets up this device step by step |
| `start`, `stop`, `restart` | Controls the background program. `start` also starts it at every login, `stop` turns that off |
| `status` | Shows whether ipclip is running, and its peers |
| `logs`, `logs --follow` | Shows what ipclip has been doing |
| `doctor` | Finds problems and says how to fix them |
| `pair` | Pairs with another device |
| `peers` | Lists your paired devices |
| `peers rename <name> <new-name>` | Changes what a peer is called on this device |
| `peers addresses <name> <address>...` | Sets where to reach a peer, in order. `--auto` goes back to what it announces |
| `peers remove <name>` | Unpairs a device |
| `send`, `receive` | Sends files, folders, text or the clipboard by hand |
| `syncs` | Lists what was sent and received, and what is waiting. Filter with `--peer` and `--status` |
| `syncs clear` | Deletes that list. `--pending` also gives up on items that weren't sent yet |
| `sync <peer>`, `sync --all` | Contacts a peer now and sends what it missed |
| `pause`, `resume` | Stops syncing for a while. Items wait until you resume |
| `cleanup` | Removes old entries and files now, instead of once a day |
| `config`, `config get`, `config set` | Shows and changes settings |
| `completions <shell>` | Prints a script for completing commands |
| `uninstall` | Stops ipclip and deletes its data |

`status`, `peers`, `syncs`, `config` and `doctor` print JSON with `--json`. Every command has
`--help`.

## Settings

Settings are in `~/.config/ipclip/config.toml`, with an explanation of each one. Change them there or
with `ipclip config set`, then run `ipclip restart`:

```sh
ipclip config set max_item_size 50MB
```

| Setting | Default | |
|---|---|---|
| `name` | from the computer's name | Suggested to other devices when pairing |
| `port` | `7568` | The port to listen on |
| `listen` | `0.0.0.0` | The network address to listen on. This means all |
| `addresses` | empty | Where others can reach this device. Found automatically if empty |
| `encryption` | `true` | Whether others have to encrypt what they send here |
| `max_item_size` | `100MB` | The largest item to send or receive. Several files count together |
| `cache_size` | `250MB` | The most space for items that are waiting. At least twice `max_item_size` |
| `cache_mode` | `all` | `latest` keeps only the newest item for a device that can't be reached |
| `max_concurrent_peers` | `5` | How many devices to send to at the same time |
| `retry_delays_seconds` | `2, 5, 15, 30, 60` | When to try again after a failure |
| `denied_retry_minutes` | `60` | When to try again after a device declined |
| `min_free_space` | `1GB` | Decline items that would leave less space than this |
| `min_battery_percent` | `20` | Decline items below this level, unless charging |
| `poll_interval_ms` | `400` | How often to check the clipboard |
| `replay_interval_ms` | `1000` | The time between items when catching up |
| `replay_pause_seconds` | `10` | How long catching up waits after you copy something |
| `history_days` | `30` | How long to keep the list of items |
| `unsent_days` | `7` | How long to keep trying to send an item |

To use another folder than `~/.config/ipclip`, set `IPCLIP_HOME` or add `--home <folder>`.

## What is synced

- **Text**, with its formatting (HTML and RTF).
- **Images**, as PNG.
- **Files**, up to the size limit. They arrive as they were when you copied them, even if you change
  them afterwards. Received files stay available for pasting for a day if there is room.
- **Not folders.** Send them by hand. `.app` bundles are folders too.
- **Not passwords** and other items that a password manager marks as private. They are never sent or
  stored.
- **Nothing is passed on.** Only the device where you copied something sends it.

`ipclip syncs` says what happened to each item, and why if it wasn't sent. It keeps the type, the
size and file names, but not the text you copied.

Received files are marked as downloaded, so macOS checks programs before it opens them for the first
time. Extra attributes, like Finder tags, are not sent.

## Security

- Devices have to be paired once, with a code. After that, each one recognizes the other by its key.
- Every request is signed, and items are encrypted with AES-256-GCM unless the receiving device
  turned `encryption` off. Changed, repeated and incomplete data is rejected either way.
- `~/.config/ipclip` is only readable by you. What is stored there is not encrypted.
- ipclip doesn't connect devices over the internet by itself. Use a VPN like Tailscale for that.

## Troubleshooting

Start with `ipclip doctor`. It checks the settings, permissions, the firewall, the port and the
connection to every peer.

**Nothing arrives.** Run `ipclip syncs` on the device where you copied. It shows the reason, like
`waiting: low battery`. Then check that both devices are awake and that `ipclip status` says that
ipclip is running on both.

**"No route to host", but the other device is online.** macOS doesn't let ipclip use the local
network. Allow it in System Settings > Privacy & Security > Local Network. macOS may ask again after
you update ipclip.

**Copied files don't arrive, but text does.** macOS doesn't let ipclip read that folder. Allow it in
System Settings > Privacy & Security > Files & Folders, or send the files with `ipclip send`.

**The port is in use.** Choose another one on both devices with `ipclip config set port 7569`, then
run `ipclip restart`.

**Items arrive in the wrong order.** The clocks of the two devices differ. Turn on "Set time and date
automatically" on both.

**"It isn't paired with this device."** One of the devices was removed or has a new key. Run
`ipclip pair` again.

## Uninstall

```sh
ipclip uninstall
```

This stops ipclip and deletes its settings, paired devices and history. Then delete the program with
`cargo uninstall ipclip`.
