# Antivirus exceptions for Farlink

Farlink does what remote-control programs do: it captures the screen, presses keys and moves the mouse,
runs as a Windows service and updates itself. Its programs are new and not code-signed, so antivirus
programs (AVG, Avast, 360 Total Security, RAV Endpoint Protection, McAfee, Norton, Kaspersky, ESET and others)
may quarantine them, block them, or stop PowerShell while Farlink is being installed.

Add the exceptions below **before** installing, or straight after a blocked install (then look in the
antivirus' quarantine, restore what it took and install again). Windows Defender needs nothing: the Farlink
host installer adds its own Defender exclusions.

Where an antivirus asks *what* the exception is for, pick **all scans and shields** (file shield, behaviour
shield, CyberCapture / reputation checks, hardened mode). A folder exception is usually written as
`C:\Program Files\Farlink\*`.

## Farlink host (every remote computer, Windows)

| Add as exception | What it is |
|---|---|
| `C:\Program Files\Farlink\*` | The host program `farlink-host.exe`. **Updates** land here too: the new version is written as `farlink-host.new.exe`, tried, then swapped in (the previous one stays as `farlink-host.exe.old`). Without this folder excepted, each update can be blocked again. |
| `C:\ProgramData\Farlink\*` | Settings (`host.json`), `host.lock`, logs (`host.log`, `service.log`) and the installation logs (`install-logs\`). |
| `C:\Users\<name>\AppData\Local\Temp\farlink-setup\*` | Only while installing: the host is downloaded here first (`farlink-host-setup.exe`). `<name>` = the account that clicked *Yes* for administrator permission. |
| The downloaded `install-farlink.cmd` (for example `C:\Users\<name>\Downloads\install-farlink.cmd`) | Only while installing. |
| Process `C:\Program Files\Farlink\farlink-host.exe` | If the antivirus has *process* or *behaviour* exceptions: it runs as the Windows service **FarlinkHost** (as SYSTEM) and starts a second copy of itself in the signed-in person's session (screen capture, keyboard and mouse input, Ctrl+Alt+Del, sound, clipboard). |

Things the antivirus must also let happen (usually fine once the program is excepted):

* **PowerShell** must be allowed to start (`C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe`):
  the installer is a PowerShell script, and the host uses PowerShell for disk health and for the remote
  shell. Some programs (seen with AVG + 360 + RAV together) block it completely: `install-farlink.cmd` then
  says so and opens its log in Notepad.
* The host starts `powershell.exe`, `cmd.exe`, `shutdown.exe` (restart / shut down from Farlink), and while
  installing `sc.exe`, `netsh.exe`, `icacls.exe`, `reg.exe`.
* **Network** (outgoing only, nothing listens for the internet):
  * TCP to the Farlink server (HTTPS, usually port 443): the control connection. If the antivirus has a
    *web shield / HTTPS scanning*, add the server's address (e.g. `remote.example.com`) to its exceptions
    there: a shield that looks inside secure connections can break the always-open connection, and the
    computer then keeps going offline.
  * UDP to the server's port 3478 and between the two computers (any port): the faster direct connection.
    If it is blocked Farlink still works, through the server.
  * UDP broadcasts to ports 9 and 7 on the local network: Wake-on-LAN for other computers.

## Farlink app (the computer you connect from, Windows)

| Add as exception | What it is |
|---|---|
| `C:\Users\<name>\AppData\Local\Programs\Farlink\*` | The installed app `farlink.exe` and its updates (`farlink.new.exe`, `farlink.exe.old`, `downloaded.old.exe`). |
| `C:\Users\<name>\AppData\Local\farlink\bin\*` | Where updates go when the app's own folder can't be written (an app installed in Program Files). |
| `C:\Users\<name>\AppData\Roaming\farlink\*` | Settings, sign-ins, window places, `app.lock`. |
| The downloaded `farlink.exe` (for example in `Downloads`) | Only for the first start: it installs itself into `AppData\Local\Programs\Farlink` and the downloaded file is removed. |
| Process `...\AppData\Local\Programs\Farlink\farlink.exe` | If the antivirus has *behaviour* exceptions: while you control a computer, the app holds the keyboard (a keyboard hook) so Alt+Tab and the Windows key reach the remote computer. Behaviour shields may call that a keylogger. |

The app also starts at sign-in (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`), may add itself to
Claude Desktop's settings when you click *Connect to Claude Desktop*, and saves screenshots and recordings in
the temporary folder (`%TEMP%`). Network: the same server address as above (web shield exception), plus UDP
for direct connections.

## Linux

Antivirus programs are rare on Linux; if one runs, except:

* host: `/opt/farlink/` (program and its updates), `/var/lib/farlink/` (settings, logs),
  `/etc/systemd/system/farlink-host.service`, while installing `/run/farlink-install/` and `/tmp`;
  older installs: `~/.config/farlink/`
* app: `/usr/bin/farlink` (from the `.deb`), `~/.local/share/farlink/bin/` (updates), `~/.config/farlink/`
