# Farlink — your own remote desktop

Three programs that work together:

| Program | Runs on | What it does |
|---|---|---|
| **farlink-server** | your public server (Ubuntu/Debian) | Relay between you and your computers, web admin page, install links, temporary access links, update feed |
| **farlink-host** | every computer you want to reach (Windows 10/11, Windows Server 2016+, Ubuntu X11) | Shows the screens and accepts mouse/keyboard. It can **only be controlled** — it never controls other computers — and it only connects out to your server (no open ports needed) |
| **farlink** | your own computer | Desktop app: list of computers, one window per remote monitor, quality settings, view-only mode. `farlink mcp` lets Claude (or any MCP client) use your computers: see [5. Let Claude use your computers](#5-let-claude-use-your-computers-mcp) |

There is also a **web version**: open `https://your-domain` in any browser to manage computers, links and to view/control a computer without installing anything.

**Full step-by-step server installation guide: [INSTALL-SERVER.md](INSTALL-SERVER.md).**

### People with access to only their own computer

*People → Add person* (e.g. Anna) gives her a sign-in and a **personal install link**. A computer
installed with that link belongs to Anna: the admin page shows it in her row as *installed*, and when Anna
signs in (web or app) she sees and controls **only that computer** — no other computers, people or links.

### Files

In a control session press **Files**: a two-pane browser, *this computer* on the left, the remote
computer on the right. Select a file and press *Upload →* or *← Download* (files are never overwritten;
a copy gets “(2)” added). The browser version has a Files panel too. View-only sessions can't touch files.

### Waking sleeping computers (Wake-on-LAN)

An offline computer gets a **Wake up** button (app: its details or right-click in the list; web admin:
its row). Farlink then asks another computer that is **on in the same network** (a server is ideal) to
send the Wake-on-LAN signal: only the computer you picked wakes, the others ignore it. The
administrator can wake any computer, a person only their own; temporary links never.

It needs:

* A Farlink host of this version or newer that was **online at least once** (that is when the relay learns
  its network card), and another computer in the same LAN that is on and has an updated Farlink host.
* Wake-on-LAN switched on: in the **BIOS/UEFI** ("Wake on LAN", "Power on by PCI-E"); on **Windows** in
  Device Manager → network card → *Power Management*: "Allow this device to wake the computer" and "Only
  allow a magic packet" (to wake from *shut down*, also switch off *Fast Startup*); on **Ubuntu**
  `ethtool -s <card> wol g`, kept with NetworkManager / netplan (`wakeonlan: true`).
* A **network cable**: over Wi-Fi it rarely works. Sleep works best, hibernate usually, full shutdown
  depends on the computer.

### Disk health

Every 6 hours the host on a **Windows** computer asks Windows how its physical disks are doing (the same
data as `Get-PhysicalDisk` / `Get-StorageReliabilityCounter`): Windows' own verdict, SMART failure
prediction, SSD wear (% of rated life used), temperature, hours in use, and errors the disk could not
correct. The server keeps one point per disk per day for 180 days, so it also sees *trends*, and shows the
verdict in the app (a small disk mark in the list, a **Disk health** card in the details, also while the
computer is offline), in the web admin and through MCP (`list_computers`, `disk_health`):

* **Replace soon** (red): Windows says the disk is unhealthy or predicts it will fail, ≥ 95 % of its rated
  life is used, or uncorrectable errors went up in the last 30 days.
* **Watch** (yellow): a Windows warning or another bad state, ≥ 80 % wear, wear that at the pace of the last
  months runs out within 6 months, a few uncorrectable errors that stay the same, or a disk that runs too hot.
* **Not known**: Windows gives nothing for disks behind many RAID controllers and USB cases.

Many disks still die without warning, so this is no replacement for backups. Linux computers don't report
disk health yet.

### UPS battery health

Connect the **USB cable** from a UPS (CyberPower, APC, Eaton… any UPS that shows up in Windows as
"HID UPS Battery") to the computer it powers. The host on a **Windows** computer then reads it every 15 s:
charge, runtime left, load, mains voltage, whether it runs on battery, the UPS's own "replace battery" flag
and the result of its last self-test (CyberPower's battery voltage and battery date are known to be wrong,
so they are not used). The server keeps per UPS the day it was first seen, the runtime at full charge once a
day (with the load) and every power cut. Administrators see it in the app (a battery in front of *CPU* in the
list: its colour is the battery's health, its fill the charge, blinking during a power cut; a **UPS** card in
the details, right above *System*), in the web admin and through MCP (`list_computers`, `ups_status`):

* **Replace battery** (red): the UPS asks for a new battery, the battery failed the UPS's self-test, or the
  runtime at full charge fell to half of what it was at a similar load.
* **Watch** (yellow): a self-test warning, runtime down to 70 %, less than 3 minutes at full charge with a
  light load, in use for 3 years or more (batteries last 3–5), or an overloaded UPS.

**Run self-test...** in the UPS card (or MCP `ups_self_test`) starts the UPS's quick test after asking:
the UPS runs the computer on its battery for about 10 seconds, so a worn-out battery may switch the computer
off. It is refused during a power cut, while a test runs or with a battery under 50 %; the result shows right
next to the button within a minute, and the click is in the audit log (`ups_test`). Many UPSes never test
themselves after the first days, so run it now and then: until then "healthy" only means "nothing known
against it". Linux computers don't report UPSes yet.

### Audit log

The server records who connected to which computer and what they did there: connections (who, from
which address, with the app, a browser or an AI assistant through MCP; watching or control; through the
relay or directly), shell commands with their folder and exit code, files uploaded, downloaded and folders
made, copied text (only how long), Ctrl+Alt+Del, how much mouse and keyboard were used per minute, and
the administrator's actions (sign-ins, screenshots, wake-ups, updates, renames, links…). Never recorded:
what was typed, copied text, file contents, command output, the screen.

Sessions that go directly from viewer to computer are covered too: the host reports what was done over
its connection to the server. The log is kept on the server only, in `<data>/audit/`: one file per day
(`2026-11-30.jsonl`, one JSON object per line, UTC times), finished days compressed (`.jsonl.gz`). All
files together stay under 50 MB, the oldest go first; change it in the server config with
`"audit": {"max_mb": 100, "keep_days": 365}` (`keep_days` 0 = no age limit). Read it with the MCP tools
`audit_log` / `download_audit_logs`, on the web admin's **Audit log** page (also in each computer's menu: filter by
computer, days and text, follow one connection, download the day files), or from `/api/audit?machine=&from=&to=&q=`.

### Light on the remote computer

While someone is connected the host only captures the screens that are actually open in a viewer
window (closed/minimised windows or a hidden browser tab cost nothing), skips pictures that didn't change,
slows to 4 checks a second when the screen is idle, and on Ubuntu asks the X server what changed instead of
reading the screen over and over.

## 1. Set up the server (once)

1. Point a domain (for example `remote.example.com`) to your server.
2. Build the release (`./build-release.sh`) and copy the `dist` folder to the server.
3. On the server run:

   ```sh
   sudo ./farlink-server install --domain remote.example.com
   ```

   This installs the service, opens port 443 and publishes the programs found in `releases/`.
   The server speaks HTTPS itself: it gets a free Let's Encrypt certificate for the domain on first
   start and renews it on its own (no Caddy or nginx needed; port 80 is not used).

   Port 443 already taken by something else? Pick another port and give your own certificate
   (Let's Encrypt only checks domains on port 443):
   `sudo ./farlink-server install --domain remote.example.com --port 8443 --tls-cert fullchain.pem --tls-key privkey.pem`
   The administrator password is printed and saved in
   `/var/lib/farlink-server/initial-admin-password.txt`. Change it in the web admin (Users → the
   built-in *Administrator* row → **New password**). Rather sign in with your own name? Add yourself
   under Users as an *Administrator*, sign in with that account and **Turn off** the built-in admin
   (only possible while another administrator exists); any administrator can **Turn on…** it again
   with a new password, and `sudo farlink-server set-password NEW` on the server always does.

   Other HTTPS setups, in `/etc/farlink-server/config.json` or on the `serve` command line:
   your own certificate files (`--tls-cert fullchain.pem --tls-key key.pem`), or plain HTTP behind
   a proxy you already run (`--no-tls --bind 127.0.0.1:8470`).

## 2. Add a computer

Open `https://remote.example.com`, sign in, copy the **Add a computer** link and send it to the computer.

* **Windows**: click *Download installer*, open it, allow changes. It installs a background service
  (works at the sign-in screen, lock screen and UAC prompts), adds firewall rules and starts it.
* **Ubuntu (X11)**: paste the one-line command into a Terminal (it asks for your password: the host
  is installed as a system service). It runs all the time, follows whoever is at the screen — the
  sign-in screen, the lock screen, a signed-in desktop — and stays online without a screen otherwise
  (text console), so the shell, files, wake-up and updates still work.

The computer appears in your list within seconds. It updates itself in the background.

### Windows: AVG (and other antivirus programs)

AVG, Avast, 360 Total Security, RAV Endpoint Protection (Reason Cybersecurity) and similar programs can stop
the install or the Farlink host. Signs of it:

* the install window **flickers and closes** at once (PowerShell was not allowed to start),
* the install **stops at a step** for a long time, often the firewall step (since 0.1.91 such a step is stopped
  after 30 s and the install goes on),
* the installation log (web admin → *Installation logs*) ends without "ok", or shows a step `FAILED`,
* the computer never shows up, or goes offline soon after (the host program was removed).

The installation log shows each step live, with its time (since 0.1.92): look there first.

**What the person at the computer does (AVG AntiVirus Free):**

1. **Turn the shields off for a while.** Open AVG → **Computer** → switch off **File Shield** and
   **Behavior Shield** → choose **Stop for 1 hour**. (Or right-click the AVG icon by the clock →
   *Protection is ON* → off → *For 1 hour*.) They turn themselves back on after the hour.
2. **Add exceptions**, so AVG leaves Farlink alone afterwards: **Menu → Settings → General → Exceptions →
   Add exception**, one at a time:
   * `C:\Program Files\Farlink\*`
   * `C:\ProgramData\Farlink\*`
   * `C:\Users\<name>\AppData\Local\Temp\farlink-setup\*` (the installer downloads the host here first)
   * the downloaded `install-farlink.cmd` itself, e.g. `C:\Users\<name>\Downloads\install-farlink.cmd`
3. **Look in the quarantine**: **Menu → Quarantine**. If `farlink-host` or `install-farlink.cmd` is there,
   restore it and add it to the exceptions. AVG's bell (top right) also says what it blocked.
4. **Download `install-farlink.cmd` again** (a blocked one may be gone or damaged), right-click it →
   **Run as administrator**.
5. When the computer shows up in Farlink, the shields can go back on: the exceptions keep the host working.

The full list of folders, files and programs to except, for the host and the app, in any antivirus:
[ANTIVIRUS.md](ANTIVIRUS.md).

**More than one antivirus.** Windows → *Settings → Apps → Installed apps*: search for `security`, `360`,
`cyber`, `McAfee`, `Norton`, `antivirus`. Programs that came with other downloads (360 Total Security, CleanPro,
RAV Endpoint Protection) or a preinstalled McAfee trial fight each other and block normal Windows programs.
Keep **one** antivirus (or none: Windows Defender then switches itself back on) and uninstall the rest,
choosing *Uninstall / Remove* whenever the uninstaller offers to keep it. **Before the restart** that follows,
make sure the BitLocker recovery key is at hand (aka.ms/myrecoverykey, the Microsoft account of the PC):
removing security programs can make BitLocker ask for it.

**Still flickers?** Check whether PowerShell may start at all: Start → type `cmd` → right-click *Command
Prompt* → *Run as administrator*, then run `powershell -NoProfile -Command "echo hello"`. "Access is denied"
means something (usually one of the programs above) blocks the 64-bit PowerShell, which the installer needs;
remove that program. (Seen on a PC with AVG + 360 + RAV: the 32-bit
`C:\Windows\SysWOW64\WindowsPowerShell\v1.0\powershell.exe` still worked.) With PowerShell blocked the host
also can't read disk health, which uses PowerShell.

### Linux: the sign-in screen

Since 0.1.45 the Linux host is a root system service (`farlink-host.service` in `/etc/systemd/system`)
instead of a service of the desktop user. Nobody needs to be signed in any more, and automatic login is no
longer needed: after a restart or a Wake-on-LAN wake you get the sign-in screen and can sign in remotely.

* **Only X11 can be shown.** GDM's sign-in screen uses Wayland by default; the installer sets
  `WaylandEnable=false` in `/etc/gdm3/custom.conf`, which counts **from the next restart** (it also makes
  desktops X11, which Farlink needs anyway). LightDM and SDDM already use X11.
* Settings: `/var/lib/farlink/host.json` (root only). Logs: `/var/lib/farlink/service.log` (which session
  it follows) and `host.log`. `sudo systemctl status farlink-host` shows it.
* The host runs as root, like the SYSTEM service on Windows: the shell runs as root (it starts in the
  signed-in person's home), and uploaded files get the owner of the folder they land in.

**Moving a computer installed before 0.1.45.** Self-update can't do it (the old host runs as the desktop
user and can't become root), so run the install command once more, as a user who may use `sudo`:

1. Copy the **Add a computer** command from the web admin (any install link of this server works).
2. On the computer, in a Terminal, over SSH, or in Farlink's own **Shell** window:
   `curl -fsSL https://remote.example.com/install/TOKEN/linux.sh | sh` and type the password when asked.
   In Farlink's **Shell** window sudo can't show its password prompt, so download first and let sudo read
   the password from the input: run `curl -fsSL https://remote.example.com/install/TOKEN/linux.sh -o /tmp/fl.sh`,
   then `sudo -S sh /tmp/fl.sh` and type the password while it runs (typed input isn't put in the audit log;
   never put the password into the command itself, commands are). From Farlink's shell the installer goes on
   in the background and the connection drops for ~10 s.
3. The computer keeps its place in your list (same id, name, notes, tags); the old user service is
   stopped and removed.
4. On GDM computers, restart once so the sign-in screen is X11. After that automatic login can be
   switched off if you like.

## 3. Use it

* **Desktop app**: enter the server address and password once. Pick a computer → **Control** or **View only**.
  Every remote monitor opens in its own window; move/resize them as you like — next time they open in
  exactly the same places (remembered per computer and per monitor).
* **Picture quality**: Fast / Balanced / Sharp, or set picture size, pictures per second, compression
  and colours (full, 16-bit, 256 colours, grey) yourself. Changes apply immediately.
  Compression is either **pictures** (Auto / JPEG / PNG parts of the screen) or **Video (H.264)**:
  about a tenth of the data while things move (scrolling, video, dragging windows), and whatever
  stops moving is sent again lossless, so still text stays sharp. The choice is remembered per
  computer. Video needs the desktop app and a Farlink host of this version or newer (the browser viewer
  always uses pictures).
* **Sound**: you hear what the remote computer plays (Opus, about 12 KB/s, nothing while it is
  silent). **Mute** (the speaker button in a screen window's bar, the open connection's row, or right-click a computer
  in the list) stops it; muting is remembered per computer, and a muted computer records nothing.
  View-only sessions hear the sound too. Sound is the computer's *output* only, never a microphone.
  Ubuntu needs PulseAudio or PipeWire (standard on the desktop). In the browser viewer press
  **Sound** (browsers allow sound only after a click; Chrome, Edge, recent Firefox).
* **Temporary links**: in the web admin or the app choose *Temporary link*, decide *only watch* or
  *watch and control* and how long it works. The person opens the link in a browser or pastes it into the
  app. **Withdraw** ends their access and any open session immediately.

## 4. Updates

Build a new version (raise `version` in `Cargo.toml`, run `./build-release.sh`), copy `dist/releases`
to the server and run:

```sh
sudo farlink-server publish 0.2.0 ./releases --config /etc/farlink-server/config.json
```

Every connected computer downloads it, checks its fingerprint (SHA-256) and restarts itself — no questions asked.
The desktop app updates itself on its next start.

**Updates never interrupt work.** A computer's Farlink host is told to update only once nobody (you, a person, a
temporary link, Claude through `farlink mcp`, an open shell or files window) has been connected to that computer
for 15 minutes. A server following GitHub releases (`update_from_github`) waits the same way before replacing
itself, but for *every* computer: restarting the server ends all connections. Meanwhile the web admin's
Version page says "… found; installs once nobody has been connected for 15 min". Change the wait with
`"update_quiet_secs"` in the server settings (0 = don't wait). Asking for it yourself — **Update now** for the
server, **Update** / **Update all** for computers — doesn't wait. The desktop app restarts into its update only
while no connection is open.

On Windows the desktop app installs itself the first time it is started: the downloaded `farlink.exe`
copies itself to `%LOCALAPPDATA%\Programs\Farlink` (no administrator needed), adds Farlink to the Start
menu and the Desktop and to Settings › Apps (uninstall there, or `farlink uninstall`), starts at login,
and removes the downloaded file. Settings and sign-ins stay when it is uninstalled. `farlink --portable`
runs it from where it is instead.

## 5. Let Claude use your computers (MCP)

`farlink mcp` is an [MCP](https://modelcontextprotocol.io) server built into the desktop app. With it,
Claude Code, Claude Desktop or any other MCP client can work on your computers through your relay:

| Tool | What it does |
|---|---|
| `list_computers` | Every computer: online or not, OS, who is signed in, IP addresses, screens, CPU/memory, disk health, notes. Optional `search` |
| `screenshot` | A picture of one screen, right now (scaled to 1280 px by default, `max_size` changes it) |
| `click`, `move_mouse`, `drag`, `scroll` | The mouse, in pixels of the last screenshot of that screen |
| `type_text`, `press_keys` | Typing, and keys/shortcuts such as `ctrl+c`, `alt+tab`, `win+r`, `ctrl+alt+del` |
| `run_command` | A shell command (bash on Linux, PowerShell or cmd on Windows) with its output and exit code. The folder is kept between calls. **Administrator only** |
| `list_files`, `read_file`, `write_file`, `make_folder` | Folders and text files on the remote computer |
| `upload_file`, `download_file` | Files between the remote computer and the computer the MCP server runs on |
| `disk_health` | Health of the disks of one or every computer, worst first: verdict, reasons, wear, temperature, errors (see [Disk health](#disk-health)) |
| `ups_status` | The UPS of one or every computer, worst first: battery verdict and why, charge, runtime, load, power cuts, last self-test (see [UPS battery health](#ups-battery-health)) |
| `ups_self_test` | Start a UPS's quick self-test and wait for the result (the computer runs ~10 s on the battery) |
| `wake_computer` | Wake a sleeping computer (Wake-on-LAN, see [Waking sleeping computers](#waking-sleeping-computers-wake-on-lan)) |
| `audit_log` | Who connected where and what they did (see [Audit log](#audit-log)), filtered by computer, days and text. **Administrator only** |
| `download_audit_logs` | The audit log's files, saved here to search with `zgrep`/`jq`. **Administrator only** |

It is for **administrators only**: a person (role User) is refused, by `farlink mcp` and by the relay.
Files are never overwritten (a copy gets "(2)" added).
A computer's connection closes after 2 minutes without a tool call, so it leaves the *Connected now*
list (the next call reconnects, in the same shell folder).
`--read-only` keeps only the tools that look: `list_computers`, `disk_health`, `screenshot`, `list_files`, `read_file`,
`download_file`, `ups_status`, `audit_log`, `download_audit_logs`.

**Signing in** (the first one found is used):

1. `FARLINK_PASSWORD` in the environment: the built-in administrator's password, or an Administrator
   account's together with `--user <sign-in name>` (or `FARLINK_USER`).
2. `FARLINK_TOKEN`: a session token.
3. The desktop app's own sign-in: sign in once in the app (same server) and nothing else is needed.
   Pressing *Sign out* in the app ends it, for the MCP server too.

The server address comes from `--server https://remote.example.com`, `FARLINK_SERVER`, or the app's settings.

### Claude Code

Signed in in the app already:

```sh
claude mcp add farlink -- farlink mcp
```

With a password instead (`--scope user` makes it available in every project):

```sh
claude mcp add farlink --scope user -e FARLINK_PASSWORD='your admin password' -- farlink mcp --server https://remote.example.com
```

Then ask, for example: *"List my Farlink computers"*, *"How much disk space is left on the office PC?"*,
*"Take a screenshot of Anna's laptop and close the error dialog"*. Run `claude mcp list` to see that it connects;
in a session `/mcp` shows its tools.

### Claude Desktop

Easiest: in the Farlink app, click **Connect to Claude Desktop** in the bottom bar (administrators only: shown while you are signed in,
Claude Desktop is installed and Farlink isn't in its settings yet), then quit and start Claude Desktop again.
It adds `farlink mcp` with no server or password, so Claude uses the account signed in in the app.

By hand: Settings → Developer → *Edit Config* opens `claude_desktop_config.json`. Add:

```json
{
  "mcpServers": {
    "farlink": {
      "command": "farlink",
      "args": ["mcp", "--server", "https://remote.example.com"],
      "env": { "FARLINK_PASSWORD": "your admin password" }
    }
  }
}
```

On Windows put the full path in `command` (for example `C:\\Users\\you\\AppData\\Local\\Programs\\Farlink\\farlink.exe`). Restart Claude Desktop;
Farlink's tools appear under the tools (🔨) button. Leave out `env` if you are signed in in the app on that computer.

### Other MCP clients

Anything that runs a local (stdio) MCP server works: the command is `farlink mcp`, with the options and
environment above. Messages go one JSON-RPC message per line on stdin/stdout; errors and logs go to stderr
(`RUST_LOG=info` for more).

**Be careful:** this gives the assistant the same power over your computers as you have — someone may be
working on them. Clients ask before each tool call unless you allow it; keep that on for `run_command` and
the input tools, or use `--read-only`.

## Building

```sh
make            # release builds for Linux and Windows + the ready dist/ folder
make linux      # Linux x86_64 only        make windows   # Windows x86_64 only
make linux-arm64                           make package   # dist/ as farlink-<version>.tar.gz
make test       # all tests                make check     # compile-check Linux + Windows
make help       # list of everything
```

## Working on it, GitHub and automatic builds

This folder is a complete, self-contained project: you can keep working in it, copy it anywhere, or
make it its own GitHub repository:

```sh
git init && git add . && git commit -m "Farlink"
git remote add origin git@github.com:<you>/farlink.git && git push -u origin main
```

GitHub then builds and tests every push automatically (*Actions* tab; the programs are under each
run's *Artifacts*). To publish a version, set `version` in `Cargo.toml` (e.g. `0.2.0`), commit, and push
a matching tag:

```sh
git tag v0.2.0 && git push origin v0.2.0
```

That builds Linux (x86_64 and ARM64) and Windows and creates a GitHub Release with every program, the
ready-to-install `farlink-0.2.0.tar.gz` and checksums. `AGENTS.md` is a map of the source code for
AI coding assistants (and people).

## For developers

```sh
cargo build                      # all three programs
cargo test                       # unit + end-to-end tests (real relay, host and viewers)
cargo test -- --ignored          # also real X11 screen capture on this machine
./target/debug/farlink --demo    # the app with sample computers, no server needed
./target/debug/farlink-server serve --url http://127.0.0.1:8470 --data ./data   # local server
./target/debug/farlink-host run --demo --server http://127.0.0.1:8470 --token <install token>
```
