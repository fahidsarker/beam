<p align="center">
  <img src="logo.png" alt="Beam. Any files, anywhere." width="560">
</p>

<p align="center">
  <a href="https://github.com/fahidsarker/beam/actions/workflows/ci.yml"><img src="https://github.com/fahidsarker/beam/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg" alt="Platforms: macOS and Linux">
  <a href="https://buymeacoffee.com/fahidsarker"><img src="https://img.shields.io/badge/buy%20me%20a%20coffee-FFDD00.svg?logo=buymeacoffee&logoColor=black" alt="Buy me a coffee"></a>
</p>

# beam

beam sends files, folders and text directly between your own devices, at home or over the internet,
without a server in between. A device can receive while you use it for something else, from the
devices you choose. If you like, beam also syncs the clipboard and keeps a history of it.

```sh
beam receive ./inbox                       # on one device
beam send ./dir photo.jpg --to work-mac    # on the other
```

![The shared folders of another device in the terminal, with a preview of a file](screenshots/browse.png)

- [Install](#install)
- [Update](#update)
- [Set up](#set-up)
- [Send and receive](#send-and-receive)
- [Always receive from a device](#always-receive-from-a-device)
- [Share folders](#share-folders)
- [Browse a device](#browse-a-device)
- [Reach a device over the internet](#reach-a-device-over-the-internet)
- [Sync the clipboard](#sync-the-clipboard)
- [Keep a history](#keep-a-history)
- [Linux](#linux)
- [Commands](#commands)
- [Settings](#settings)
- [Security](#security)
- [Troubleshooting](#troubleshooting)
- [Uninstall](#uninstall)
- [Development](#development)
- [Support](#support)
- [License](#license)

## Install

beam runs on macOS and Linux. Install it on every device you want to use:

```sh
curl -fsSL https://raw.githubusercontent.com/fahidsarker/beam/main/install.sh | sh
```

This downloads the latest [release](https://github.com/fahidsarker/beam/releases) and puts `beam` in
`~/.local/bin`. If that folder isn't in your `PATH`, it is added to `~/.zshrc`, or on Linux to
`~/.bashrc` if you use bash. To choose another folder:

```sh
curl -fsSL https://raw.githubusercontent.com/fahidsarker/beam/main/install.sh | BEAM_INSTALL_DIR=/usr/local/bin sh
```

There are downloads for arm64 and x86_64. On Linux, they need glibc 2.28 or newer, which Debian 10,
Ubuntu 20.04, Fedora 29 and later versions have.

**To build it yourself**, for example on Alpine Linux, you need [Rust](https://rustup.rs) 1.90 or
newer, and on Linux also a C compiler, like the package `build-essential` or `gcc`. This puts `beam`
in `~/.cargo/bin`:

```sh
cargo install --git https://github.com/fahidsarker/beam --locked
```

To complete commands with the Tab key, add this to `~/.zshrc`, after `compinit`, or to
`~/.bashrc` with `bash` instead of `zsh`:

```sh
source <(beam completions zsh)
```

`fish`, `elvish` and `powershell` work too.

## Update

```sh
curl -fsSL https://raw.githubusercontent.com/fahidsarker/beam/main/update.sh | sh
```

This replaces `beam` where it is installed, if there is a newer release, and restarts it if it is
running. Your settings, paired devices and history stay. If `beam` isn't in your `PATH` or in
`~/.local/bin`, set `BEAM_INSTALL_DIR` to its folder, as above.

## Set up

Run this on each device and answer the questions:

```sh
beam setup
```

On the last question, let the first device show a pairing code. On the second device, say that the
other one already shows a code, and type it in.

You can do the same without `setup`:

```sh
beam start                                   # on both
beam pair                                    # on the first: shows a code
beam pair work-mac 192.168.1.20 1234-5678    # on the second: uses it
```

Here, `work-mac` is what you want to call the first device on the second one. To name the second one
too, run `beam pair laptop` on the first instead.

A code works once, for 5 minutes, while `beam pair` is open.

A first day with beam can then look like this, with `work-mac` and `laptop`:

```sh
# send something once
beam receive ./dir                             # on work-mac
beam send trip.mp4 --to work-mac               # on laptop

# from now on, without waiting for each other
beam inbox on ~/Inbox --from laptop            # on work-mac

# let laptop help itself
beam share images:~/Pictures:ro --to laptop    # on work-mac
beam ls work-mac:images                        # on laptop
beam fetch work-mac:images/2026/photo.jpg
beam work-mac                                  # or look around in the terminal
```

A place is always written the same way: `laptop` is the device, `laptop:` is its shared folders, and
`laptop:videos/2026` is a folder or file in them.

## Send and receive

`beam send` sends files and folders of any size to a paired device. There are two places where they
can go:

- **To the device**, with `--to work-mac`. It decides where they are saved. It has to run
  `beam receive` while you send, or [always receive](#always-receive-from-a-device) from yours.
- **Into a shared folder**, with a `:` after the name, like `--to work-mac:videos`. You decide where
  they are saved, and nobody has to do anything on the other device. It has to
  [share folders](#share-folders) with you first.

```sh
beam receive ./output                      # on the receiving device
beam send ./dir photo.jpg --to work-mac    # on the sending device
```

This creates `output/dir` and `output/photo.jpg`. Existing files are never replaced: a second `dir`
becomes `dir (2)`.

Without `--to`, beam lists your peers, and you choose one with the arrow keys. Enter sends to it, and
`l` opens its shared folders. If you only have one peer, it is sent there without asking:

```sh
beam send ./dir photo.jpg
```

| Sending | |
|---|---|
| `beam send photo.jpg ./dir --to work-mac` | Sends files and folders to the device |
| `beam send photo.jpg --to work-mac:videos/2026` | Sends them into that [shared folder](#share-folders) |
| `beam send photo.jpg --to work-mac:` | Lets you [choose the shared folder](#choose-a-folder-to-send-into) |
| `beam send --text "hello" --to work-mac` | Sends text. It is saved as `text.txt` |
| `beam send --clipboard --to work-mac` | Sends what is on the clipboard |

Text and the clipboard always go to the device, and never into a shared folder. `beam send` alone sends
nothing.

`q`, Esc or Ctrl+C leaves the list of peers without sending anything, and the command then counts as
failed. In scripts, always add `--to`: a second peer may be paired later, and the list needs a terminal.

| Receiving | |
|---|---|
| `beam receive ./output` | Saves what peers send in this folder, until Ctrl+C. Without a folder, it uses the current one |
| `beam receive ./output --once` | Stops after one transfer |
| `beam receive ./output --from laptop` | Only accepts items from `laptop` |
| `beam receive --clipboard` | Puts items on the clipboard. The limit for copied items applies |
| `beam receive ./output --clipboard` | Saves files in the folder and also puts them on the clipboard. Text and images only go to the clipboard |

If the other device can't be reached or doesn't accept the transfer, `beam send` says so and stops.
Nothing is sent later. A transfer that breaks off leaves nothing behind and has to be started again.

On a Mac, received files are marked as downloaded, so macOS checks programs before it opens them for
the first time. Extra attributes, like Finder tags, are not sent.

A file whose name doesn't work on the receiving device stops the transfer, and the error names it.
That can happen with names that only differ in upper and lower case, which most Macs can't tell apart.

## Always receive from a device

Name a device once, and beam accepts what it sends from then on, without an open `beam receive`:

```sh
beam inbox on ./inbox --from laptop
```

The command returns right away, and the choice survives restarts. You can name several devices after
`--from`. Use `--clipboard` instead of a folder or next to it, as above.

```sh
beam inbox                     # shows the devices and where their items go
beam inbox off laptop          # ends it
```

- To change the folder, run the first command again.
- If you also have a `beam receive` open, it gets the items first.
- If the folder is gone, for example because its disk is unplugged, transfers are declined. beam
  doesn't create it again.
- On a Mac, folders like Desktop and Documents need your permission. macOS asks once.

## Share folders

Give a folder a name, and say which peers it is for. They can then get files from it, and put files
into it, whenever they like, while you do something else:

```sh
beam share images:~/Pictures:ro videos:~/Movies --to laptop    # on the device with the files

beam ls work-mac:images                        # on laptop: lists what is there
beam fetch work-mac:images/2026/photo.jpg      # saves it in the current folder
beam fetch work-mac:images/2026 ./pictures     # a whole folder, into another one
beam send ./trip.mp4 --to work-mac:videos/new  # creates the folder "new" if it is missing
beam send ./trip.mp4 --to work-mac:            # lets you choose the folder
```

`:ro` means that peers can only read. Without it, they can also add, replace, move and delete files, so
add `:ro` unless you want that. What a peer deletes is gone for good.

Each peer only sees the folders that are for it, and can't find out about the others. Two peers can even
have different folders under the same name.

**The first folder that you share with a peer also gives it access**, if beam is running. After that,
access is a switch of its own: while it is paused, sharing another folder doesn't turn it on again.
`beam share` always says who can use the folders now, and what to run for the others.

| On the device with the files | |
|---|---|
| `beam share` | Lists the shared folders, who each one is for, and who has access now |
| `beam share images:~/Public --to phone tablet` | Shares a folder with several peers. If one already has a folder with this name, it is replaced. Several folders can be named at once |
| `beam share music:~/Music:ro --all-peers` | Shares it with every peer that is paired now. Devices that you pair later get nothing |
| `beam share remove images --from laptop` | Stops sharing a folder with a peer. The folder itself stays as it is |
| `beam share remove images --all-peers` | Stops sharing it with everyone |
| `beam share pause laptop`, `beam share pause` | No access for one peer, or for everyone. The folders stay set up |
| `beam share resume laptop` | Gives access again. Several peers can be named |

| On the other device | |
|---|---|
| `beam ls work-mac` | Lists the shared folders |
| `beam ls work-mac:images/2026` | Lists what is in a folder |
| `beam fetch work-mac:images/photo.jpg --force` | Replaces a file that is already there. A folder is merged: files with the same name are replaced, and the others stay |
| `beam send a.jpg ./dir --to work-mac:videos/2026` | Sends files and folders into a folder. It prints where they are on the other device |
| `beam send a.jpg --to work-mac:videos --force` | Replaces files that are already there, and merges folders, like `fetch` |

- All of this applies at once, also to downloads and uploads that are running, and survives restarts.
  Only changes that you make in the settings file yourself need a `beam restart`.
- `beam peers rename` keeps the folders that you share with a peer, and `beam peers remove` stops
  sharing them.
- Without `--force`, nothing is ever replaced.
- If the connection breaks off, the download goes on where it was. If it can't, or if you press
  Ctrl+C, nothing is left behind.
- An upload that breaks off has to be started again. Nothing is saved until all of it arrived.
- What comes after the `:` is always a folder. `--to work-mac:videos/new.mp4` creates a folder with
  that name.
- What you send into a folder doesn't need `beam receive`, and is not in the history.
- Links work if they stay inside the shared folder. In a folder that you fetch, links that lead out
  of that folder are left out.
- If the disk of a shared folder is unplugged, the folder is listed as unavailable.
- It needs `encryption`, which is on by default. While it is off on either device, there is no access.

**Think before you share your whole home folder.** It holds keys and passwords in hidden files, and
with write access a peer could run programs on this device, for example through `~/.zshrc`. beam warns
you about it.

**If beam doesn't start after an update** and says that a folder "doesn't say which peer it is for", your
settings are from before each shared folder was for one peer. In `~/.config/beam/config.toml`, put the
name of the peer in front, with one entry for each peer that should have the folder:

```toml
mounts = ["images:/Users/me/Pictures:ro"]           # before

mounts = [                                          # now
    "laptop/images:/Users/me/Pictures:ro",
    "phone/images:/Users/me/Pictures:ro",
]
```

## Browse a device

`beam work-mac` shows the shared folders of a device in your terminal, with the layout and the keys of
[yazi](https://yazi-rs.github.io): the folder around the open one, the open folder, and a preview.
`beam work-mac:images/2026` starts in that folder.

Tab `1` is the other device, and tab `2` this one, starting in the current folder. To download, press
`y` on a file or folder, then `2`, then `p`. To upload, do the same the other way round.

| Key | |
|---|---|
| `h` `j` `k` `l`, arrows | Move. `l` opens a folder, `h` leaves it |
| `gg`, `G` | Go to the first or last one |
| Page Up/Down, Ctrl+B/F, Ctrl+U/D | Move by a page, or half a page |
| `J`, `K` | Move the preview |
| Enter | Opens a folder, or downloads a file into the folder that is open in tab `2` |
| `1`, `2`, Tab | Switches between the two devices |
| Space, `v`, Ctrl+A, Ctrl+R | Marks one, a range, all, or the ones that are not marked. Esc removes the marks, and then the filter |
| `y`, then `p` in the other tab | Copies |
| `x`, then `p` elsewhere in the same shared folder | Moves, on the other device |
| `P` | Like `p`, but replaces files with the same name, and merges folders. Moving never replaces anything |
| `Y`, `X` | Forgets what `y` or `x` was pressed on |
| `d`, `D` | Deletes for good, after a question that says how many files that are |
| `a`, `r` | Creates a folder, renames |
| `/`, then `n` and `N` | Finds a name in the open folder |
| `f` | Only shows names with this text |
| `.` | Shows or hides names that start with a dot |
| `,`, then `a` `m` `s` `e` | Sorts by name, time, size or extension. Upper case reverses it |
| F5 | Loads everything again, for example once the other device is back |
| `w` | Shows the transfers. There, `x` stops one |
| `~`, F1 | Shows the keys |
| `q`, Ctrl+C | Leaves. That stops what is still running, so `q` asks first |

- Transfers run one after another, while you go on.
- Files of this device can't be changed here, only uploaded.
- A link is moved, renamed or deleted itself, and not what it leads to.
- A folder that has beam's own files somewhere in it can't be moved or deleted.
- If a peer is called like a command, such as `share` or `inbox`, use `beam browse <peer>`.

### Choose a folder to send into

`beam send ./trip.mp4 --to work-mac:` opens the same view, but only with the other device. So does `l`
in the list of peers, if you leave out `--to`. Open a folder
with `l` or Enter, and press `p` to send into it. The line at the bottom always says which folder that
is: the open one, and not the one that is highlighted in it. Then the view closes, and the files are
sent as if you had typed the folder.

- `a` creates a folder. Renaming, moving and deleting are off here, and so is everything else that has
  to do with marks, transfers and this device.
- `q` or Ctrl+C leaves without sending anything. The command then counts as failed, so
  `beam send ./trip.mp4 --to work-mac: && rm ./trip.mp4` keeps the file.
- To replace files that are already there, add `--force` to the command. `P` doesn't do that here.
  Without `--to`, Enter then opens the shared folders too, because nothing can be replaced elsewhere.
- Scripts have to name the folder, because this needs a terminal.

## Reach a device over the internet

If both devices are in a VPN like Tailscale, there is nothing to do: beam finds those addresses.

Otherwise, run a tunnel or a web proxy that leads to beam, and give its URL to the other device. The
URL works wherever an address does:

```sh
beam pair work-mac https://beam.example.com 1234-5678
```

Devices only pair once. If there are more ways to reach one that is already paired, add as many
addresses as you like. No code is needed: beam contacts the device at each one, and adds them only if
its key proves that it is the same device.

```sh
beam peers addresses work-mac --add https://beam.example.com 192.168.1.20:7569
```

beam tries addresses in order, URLs last, until the device answers. To choose the order yourself,
give the whole list:

```sh
beam peers addresses work-mac https://beam.example.com 192.168.1.20
```

To have a device tell its peers about its URL by itself, run this on it:

```sh
beam config set public_urls https://beam.example.com
beam restart
```

**[Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/)**,
for a domain that is on Cloudflare:

```sh
cloudflared tunnel login
cloudflared tunnel create beam
cloudflared tunnel route dns beam beam.example.com
cloudflared tunnel run --url http://localhost:7568 beam
```

**[Caddy](https://caddyserver.com)**, on a computer that can be reached from the internet. This is
the whole `Caddyfile`:

```
beam.example.com {
    reverse_proxy localhost:7568
}
```

- beam needs a host name of its own. `https://example.com/beam` doesn't work.
- Large files are sent in pieces of 32MB, so the proxy has to allow uploads of 33MB. Cloudflare and
  Caddy do. In nginx, set `client_max_body_size 40m;`.
- Don't put a login page or a bot check in front of it.
- What goes through a URL is always encrypted by beam itself, so the tunnel can't read it.

## Sync the clipboard

Copy on one device, paste on the others. This is off until you turn it on, on each device that
should take part:

```sh
beam clip on
```

| | |
|---|---|
| `beam clip` | Shows whether it is on |
| `beam clip off` | Stops it. beam no longer looks at the clipboard |
| `beam clip sync`, `beam clip sync laptop` | Contacts all peers, or one, now and sends what they missed |
| `beam clip pause`, `beam clip resume` | Stops syncing for a while |

- **Text** is synced with its formatting (HTML and RTF), and **images** as PNG.
- **Files** are synced up to the size limit, as they were when you copied them.
- **Folders** are not. Send them by hand. `.app` bundles are folders too.
- **Passwords** and other items that a password manager marks as private are never sent or stored.
- **Nothing is passed on.** Only the device where you copied something sends it.

If a device can't be reached, beam tries again for about 2 minutes and then drops the copy. With the
history on, the device gets what it missed when it is back, for up to 7 days.

The first time you copy files from a folder like Desktop on a Mac, macOS asks whether beam may read
it. Allow it, then copy the files again.

## Keep a history

```sh
beam clip history on                   # holds up to 250MB
beam clip history on --size 1GB        # or as much as you like
```

Then `beam clip history` lists the newest items. Choose one with the arrow keys and press Enter to
copy it again. Esc leaves.

The history keeps what you copy while clipboard sync is on, what arrives from other devices, and
text and images you send by hand. Of files that you send or receive by hand it only keeps where they
are. When it is full, the oldest items go first.

| | |
|---|---|
| `beam clip history --peer laptop` | Prints what was sent to and received from `laptop` |
| `beam clip history --status failed` | Prints what didn't arrive, and why |
| `beam clip history -n 50` | Prints the last 50 items |
| `beam clip history off` | Stops keeping new items. What is there stays |
| `beam clip history clear` | Deletes everything in it |

While the history is off, beam keeps no record of what was sent and received.

## Linux

Sending, receiving and the history work the same everywhere, also on servers without a screen.

**In the background.** `beam start` sets up a systemd service for your user, `beam.service`, which
starts when you log in and stops when you log out. On a server, let it run all the time:

```sh
loginctl enable-linger
```

Without systemd, like in a container, `beam start` works too, but you have to run it again after a
restart.

**The clipboard** needs a desktop session:

| Desktop | |
|---|---|
| X11, any desktop | Works |
| Wayland with KDE Plasma, Sway, Hyprland and others that have the "data control" protocol | Works |
| Wayland with GNOME | GNOME doesn't let background programs use the clipboard. beam goes through XWayland instead, which can miss copies. `beam doctor` says if that is the case |

- Text, HTML, RTF, PNG images and copied files are synced. Text that is only selected with the mouse
  is not.
- Items that a password manager marks as private, like KeePassXC does, are left alone.
- On Linux, the clipboard belongs to the program that filled it. What beam put there is gone when
  beam stops.
- beam finds the desktop by itself, also if you log in after beam started. That works if your desktop
  tells systemd about itself, as most do. If not, add this to what your desktop runs at login:

  ```sh
  systemctl --user import-environment DISPLAY XAUTHORITY WAYLAND_DISPLAY
  ```

## Commands

<details>
<summary>The output of <code>beam --help</code></summary>

![The list of commands that beam --help prints](screenshots/help.png)

</details>

**Move files**

| Command | What it does |
|---|---|
| `send <path>... --to <peer>` | [Sends](#send-and-receive) files and folders to a device, which decides where they are saved. Without `--to`, you choose the device in a list |
| `send <path>... --to <peer>:<folder>` | Sends them [into a shared folder](#share-folders). `--force` replaces files and merges folders |
| `send <path>... --to <peer>:` | Lets you [choose the shared folder](#choose-a-folder-to-send-into) in the terminal |
| `send --text <text> --to <peer>` | Sends text |
| `send --clipboard --to <peer>` | Sends what is on the clipboard |
| `receive [folder]` | [Accepts](#send-and-receive) what peers send, until Ctrl+C. Without a folder, it uses the current one. `--once` stops after one transfer, `--from <peer>` only accepts that one, and `--clipboard` puts it on the clipboard |
| `fetch <peer>:<path> [folder]` | [Downloads](#share-folders) a file or folder. `--force` replaces |
| `ls <peer>`, `ls <peer>:<folder>` | Lists the shared folders of a peer, or what is in one |
| `<peer>`, `browse <peer>` | [Looks around](#browse-a-device) in the terminal, and moves files both ways. Also `<peer>:<folder>` |

**Devices**

| Command | What it does |
|---|---|
| `pair`, `pair <name>` | Shows a code to pair with another device, and names that device |
| `pair <name> <address> <code>` | Uses the code that the other device shows |
| `peers` | Lists your devices |
| `peers rename <name> <new-name>` | Changes what a peer is called on this device. Its shared folders stay |
| `peers remove <name>` | Unpairs a device, and stops sharing folders with it |
| `peers addresses <name> <address>...` | Sets where to [reach](#reach-a-device-over-the-internet) a peer, in order. `--auto` uses what it announces |
| `peers addresses <name> --add <address>...` | Adds addresses, after checking that the same device answers there |

**Always on**

| Command | What it does |
|---|---|
| `inbox` | Shows who may [always send here](#always-receive-from-a-device), and where it goes |
| `inbox on <folder> --from <peer>...` | Always accepts from these peers. With `--clipboard` instead of a folder or next to it |
| `inbox off <peer>` | Ends that |
| `share` | Lists [shared folders](#share-folders), and who can use them |
| `share <name>:<folder>... --to <peer>...` | Shares folders and gives access. `:ro` at the end lets peers only read, and `--all-peers` is for all that are paired now |
| `share remove <name>... --from <peer>...` | Stops sharing them. Also with `--all-peers` |
| `share pause [peer]...` | No access for now, the folders stay set up. Without a name, for everyone |
| `share resume <peer>...` | Gives access again |
| `clip` | Shows whether the clipboard is [synced](#sync-the-clipboard) |
| `clip on`, `clip off` | Starts or stops syncing |
| `clip pause`, `clip resume` | Stops for a while |
| `clip sync [peer]` | Sends what was missed now |
| `clip history` | [Shows the history](#keep-a-history) of what was synced, and of what was sent and received by hand. `on`, `off` and `clear` change it |

**This device**

| Command | What it does |
|---|---|
| `setup` | Sets up this device step by step |
| `start`, `stop`, `restart` | Controls the background program. `start` also starts it at every login, `stop` turns that off. See also [Linux](#linux) |
| `status` | Shows what is running and turned on |
| `doctor` | Finds problems and says how to fix them |
| `logs`, `logs --follow` | Shows what beam has been doing. File names and content are never logged |
| `config`, `config get`, `config set` | Lists settings, and shows or changes one |
| `cleanup` | Removes expired items and unneeded files now, instead of once a day |
| `completions <shell>` | Prints a script for completing commands with Tab |
| `uninstall` | Stops beam and deletes its data |

`status`, `peers`, `inbox`, `clip history`, `config` and `doctor` print JSON with `--json`.
Every command has `--help`. `beam -v` or `beam --version` prints the version.

Commands from before that have another name now, like `mount`, `serve` and `receive --list`, don't run
any more. They print the new one.

## Settings

Settings are in `~/.config/beam/config.toml`, with an explanation of each one. Change them there or
with `beam config set`, then run `beam restart`:

```sh
beam config set max_item_size 50MB
```

| Setting | Default | |
|---|---|---|
| `name` | from the computer's name | Suggested to other devices when pairing |
| `port` | `7568` | The port to listen on |
| `listen` | `0.0.0.0` | The network address to listen on. This means all |
| `addresses` | empty | Where others can reach this device. Found automatically if empty |
| `public_urls` | empty | URLs of your [tunnel or proxy](#reach-a-device-over-the-internet), tried after the addresses |
| `encryption` | `true` | Whether others have to encrypt what they send here. Needed to [share folders](#share-folders) |
| `mounts` | empty | The shared folders, one entry for each peer, like `"laptop/images:/Users/me/Pictures:ro"`. Change them with `beam share` |
| `max_item_size` | `100MB` | The largest item to sync, or to receive on the clipboard. Several files count together |
| `max_concurrent_peers` | `5` | How many devices to send to at the same time |
| `retry_delays_seconds` | `2, 5, 15, 30, 60` | When to try again after failing to send a copy |
| `denied_retry_minutes` | `60` | When to try again after a device declined |
| `min_free_space` | `1GB` | Decline items that would leave less space than this |
| `min_battery_percent` | `20` | Decline copies below this level, unless charging |
| `poll_interval_ms` | `400` | How often to check the clipboard |
| `replay_interval_ms` | `1000` | The time between items when catching up |
| `replay_pause_seconds` | `10` | How long catching up waits after you copy something |
| `unsent_days` | `7` | With the history on, how long to keep copies for a device that is away |

### Another port

`start`, `restart` and `setup` take a port and save it as the `port` setting. If the port is taken,
nothing changes:

```sh
beam restart --port 7569
```

Other devices learn the new port when beam starts, if they can be reached. Addresses that you typed
yourself, with `peers addresses`, have to be changed by hand.

### Another settings file or folder

- `--config <file>` or `BEAM_CONFIG` uses another settings file, for example one that you keep with
  your dotfiles. Everything else stays in `~/.config/beam`. beam remembers the file at login. Give
  it to the other commands too, or they say which file beam is using.
- `--home <folder>` or `BEAM_HOME` uses another folder than `~/.config/beam` for everything.

Two beams on one computer need two folders and two ports:

```sh
beam --home ~/.config/beam-2 start --port 7569
beam --home ~/.config/beam-2 status
```

## Security

- Devices have to be paired once, with a code. After that, each one recognizes the other by its key.
- Only paired devices can send, and only while `beam receive` is open, after you named them with
  `beam inbox on`, or if both devices sync the clipboard. Sending into a shared folder is separate: it
  only needs access, and a folder for that device without `:ro`.
- Every request is signed, and items are encrypted with AES-256-GCM. Changed, repeated and incomplete
  data is rejected. If you turn `encryption` off, items sent to this device over plain addresses are
  not encrypted, but still signed.
- Only the peers that you share a folder with have access, until you use `beam share pause`. Each one
  only gets the folders that are for it, and nothing outside of them. The folders of others look like
  ones that don't exist. beam's own folder and its settings file can't be reached, even through a
  shared folder around them.
- Requests about shared folders are always encrypted, including the names of files and folders. Others
  on the network can still see which devices talk to each other, when, and how much.
- beam keeps no record of what peers do in your shared folders. The log only says that they did
  something.
- With a public URL, anyone can reach beam, but it only answers paired devices, and a new one while
  `beam pair` is open. After 3 wrong codes the code stops working.
- `~/.config/beam` is only readable by you. What is stored there, including the history, is not
  encrypted.

## Troubleshooting

Start with `beam doctor`. It checks the settings, permissions, the firewall, the port, the folders
you receive into, your shared folders and the connection to every peer.

**"No route to host", but the other device is online.** On a Mac, macOS doesn't let beam use the
local network. Allow it in System Settings > Privacy & Security > Local Network. macOS may ask again
after you update beam. If the other device runs Linux, its firewall can be the reason too.

**Other devices can't reach a Linux device.** A firewall is probably on. Open beam's port:

```sh
sudo ufw allow 7568/tcp                # Ubuntu, Debian
sudo firewall-cmd --permanent --add-port=7568/tcp && sudo firewall-cmd --reload    # Fedora
```

**"There is no clipboard" on Linux.** beam found no desktop session, or one that doesn't let
background programs use the clipboard. See [Linux](#linux).

**Copies don't arrive.** Check with `beam status` that beam is running and clipboard sync is on, on
both devices. To see the reason for each item, run `beam clip history on`, copy something again and
run `beam clip history --status waiting`.

**Copied files don't arrive, but text does.** On a Mac, macOS doesn't let beam read that folder. Allow
it in System Settings > Privacy & Security > Files & Folders, or send the files with `beam send`.

**A URL doesn't work.** `beam doctor` tries each one and explains the answer. Usually beam isn't
running behind the tunnel, the proxy limits uploads to less than 33MB, or a login page is in front.

**The port is in use.** Choose another one with `beam start --port 7569`, or with
`beam restart --port 7569` if beam is running.

**Items arrive in the wrong order.** The clocks of the two devices differ. Let both set their date and
time automatically.

**"It isn't paired with this device."** One of the devices was removed or has a new key. Run
`beam pair` again.

## Uninstall

```sh
beam uninstall
```

This stops beam and deletes its settings, paired devices and history. A settings file outside
`~/.config/beam` is left alone. Then delete the program, which is in `~/.local/bin` if you didn't
choose another folder:

```sh
rm ~/.local/bin/beam
```

If you built it with `cargo install`, run `cargo uninstall beam` instead.

## Development

```sh
git clone https://github.com/fahidsarker/beam
cd beam
cargo test --locked
cargo install --path . --locked        # installs your version
```

Before you open a pull request, also run what [CI](.github/workflows/ci.yml) checks:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
```

On Linux, the clipboard tests need a few more packages, which are listed in the CI file.

To release a new version, change `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`,
and push both. Then [create a release](https://github.com/fahidsarker/beam/releases/new) with the
version as its tag, like `v0.2.0`. The [release workflow](.github/workflows/release.yml) builds beam
for every system and adds the programs to the release, which takes a few minutes.

## Support

If beam is useful to you, you can [buy me a coffee](https://buymeacoffee.com/fahidsarker).

## License

[MIT](LICENSE)
