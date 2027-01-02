# SchoolOS Edge

A small program that runs on a school's network and connects attendance and
access terminals to [SchoolOS](https://schoolos.pk). It reads punches from the
terminals, keeps them safely while the internet is down, and sends them to the
school's SchoolOS account over outbound HTTPS only: no open ports to the
internet, no VPN.

Hikvision terminals (ISAPI) are supported now. ZKTeco and Dahua drivers are
placeholders.

## Install on Windows

1. In SchoolOS HR, open **Edges** under Devices, add this PC and note its
   pairing code. A code works once, for 15 minutes.
2. On the school's PC, download `schoolos-edge-setup.exe` from the
   [latest release](https://github.com/rmhlabs/schoolos-edge/releases/latest)
   and open it.
3. Type the pairing code and press **Install**.

The setup connects to `https://api.schoolos.pk`. If your SchoolOS is on another
address, change it on the same page to `https://api.<its domain>`.

The program is not yet signed for Windows, so the browser or SmartScreen may
warn about the download. Choose **More info**, then **Run anyway**.

Opening a newer setup updates the program and keeps the connection. To remove
it, use **Installed apps** in the Windows settings.

### Without the window

```powershell
schoolos-edge-setup.exe /S /CODE=<PAIRING CODE> /CLOUD="https://api.schoolos.pk"
```

Its exit code is 0 when it worked. `install.ps1` in the release does the same
from an Administrator PowerShell, with `schoolos-edge-windows-x86_64.exe` in the
same folder:

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1 -Code <PAIRING CODE>
```

## Privacy

Edge sends data only to the SchoolOS server it is paired with: the school's
terminals and their status, punch events, the people enrolled on the terminals,
and details of the machine it runs on. It downloads updates from this
repository's releases. It sends nothing anywhere else.

## Layout

| Crate | What it is |
|---|---|
| `crates/edge` | The program |
| `crates/edge-protocol` | The messages between Edge and SchoolOS, also used by the server |

## Building

```sh
cargo build --release -p schoolos-edge
```

## Licence

[Apache-2.0](LICENSE).

## Install & state

Everything the daemon needs lives in one directory:

| Platform | Default | Override |
|---|---|---|
| Windows | `%ProgramData%\SchoolOS Edge` | `SCHOOLOS_EDGE_HOME` |
| Linux | `/var/lib/schoolos-edge` | `SCHOOLOS_EDGE_HOME` |
| macOS (dev) | `~/Library/Application Support/SchoolOS Edge` | `SCHOOLOS_EDGE_HOME` |

It holds the pairing token (mode `0600` on unix), the last-seen config, the
SQLite event buffer (`buffer.db`, WAL mode), a rolling log, and pending-update
artifacts.

## Pairing

An operator creates a pairing code in SchoolOS, then on the school machine:

```sh
schoolos-edge pair <CODE> [--cloud https://api.schoolos.pk]
```

This exchanges the code for a bearer token and edge identity. Pairing can be
re-run; it replaces the token, restarts a running service, and forgets the
terminals and waiting punches when it is another Edge.

## Running

```sh
schoolos-edge run            # foreground
schoolos-edge status         # device statuses, buffer stats, last sync
schoolos-edge discover       # SADP multicast + HTTP probe of the LAN
schoolos-edge version
```

The daemon long-polls `SyncRequest{wait_seconds: 25}`, hot-applies config
changes (starts/stops device workers), executes commands once each (results
are persisted until the cloud acknowledges them — a re-sent command replays
its stored result), and uploads buffered events in batches of 500, ascending
by serial. The cloud's `cursor` trims the buffer: at-least-once delivery
across restarts and multi-day outages.

## Service

```sh
schoolos-edge service install   # systemd unit (Linux) / Windows service
schoolos-edge service start|stop|uninstall
```

- **Linux:** writes `/etc/systemd/system/schoolos-edge.service` (Type=simple,
  Restart=always) and enables it.
- **Windows:** registers a service via the `windows-service` crate
  (`cfg(windows)`); `service install` must run elevated.

`packaging/setup.nsi` is the Windows setup, an [NSIS](https://nsis.sourceforge.io)
script around these commands. To try it without a terminal or SchoolOS, run the
`mock_terminal` and `mock_cloud` examples; `packaging/test-setup.ps1` does that in
CI.

## Self-update & signing

Every 6 h (and on `CheckUpdate`) Edge asks the cloud for the current release
on its channel (`stable`/`beta`). The response carries a URL, SHA-256 and an
Ed25519 signature of its SHA-256 digest. Edge verifies both against the public
key compiled in from `release.pub`, self-replaces (keeping `previous` for
rollback), and exits so the service manager restarts it.

If the new binary doesn't complete a successful sync within 10 minutes of
starting, the watchdog restores `previous`, restarts, and reports
`rolled_back_from` on the next sync.

**Releasing.** Set the version in `crates/edge/Cargo.toml` and push a
`v<version>` tag. The release workflow builds a draft, then waits for an approval
of the `release` environment on its run page. Once approved it signs the SHA-256
digest of each binary, attaches the signatures and `releases.json`, and
publishes.

The private key is the `EDGE_RELEASE_KEY` secret of that environment, which only
`v*` tags can use. It is never stored in this repository. To set it:

```sh
gh secret set EDGE_RELEASE_KEY --env release --repo rmhlabs/schoolos-edge < ~/.schoolos-edge/release-key.pem
```

GitHub does not give a secret back, so keep a copy of the key somewhere safe:
without it, an installed Edge accepts no more updates. If GitHub cannot sign, run
`scripts/sign-release.sh v<version>` on a machine that holds the key.

## Devices

A `DeviceConfig` from the cloud selects a `DriverKind`:

| `driver` | Status |
|---|---|
| `hikvision_isapi` | Full: events, users, cards, fingerprints, door, time, push, captures |
| `zkteco_push` | Stub — accepts pushes when implemented; currently `Unsupported` |
| `dahua_cgi` | Stub — `Unsupported` |
| unknown | Worker reports offline with "update Edge" |

### LAN push listener

When `quirks.lan_push` and the device supports it, the worker configures the
terminal to POST notifications to `http://<edge-ip>:<listen_port>/push/<device_id>`
(default `listen_port` 7380). The listener accepts JSON and
`multipart/form-data` bodies, only from configured device IPs, parses them
with the device's driver, and buffers the events. Heartbeats mark the device
online; a serial gap in a push nudges the worker into catch-up.

### Discovery

`schoolos-edge discover` sends a SADP `Probe` to `239.255.255.250:37020`,
parses `ProbeMatch` replies (model, serial, MAC, IPv4, firmware, activated),
and also probes the local /24 for unauthenticated 401s on
`/ISAPI/System/deviceInfo`. Results go to the cloud as a `DiscoveryReport`.

## Hikvision ISAPI notes (DS-K1T804AMF, V1.4.21)

- **Auth:** HTTP digest (RFC 7616), MD5 and SHA-256-sess, `qop=auth`. JSON
  everywhere with `?format=json`.
- **Events:** `POST /ISAPI/AccessControl/AcsEvent` paged by
  `searchResultPosition`/`maxResults` (max 10). This firmware rejects
  time-bounded searches — Edge searches **by serial** (`beginSerialNo`/
  `endSerialNo`, quirk `serial_search_only`) and falls back to serial when a
  time search fails. Highest issued serial: `GET …/AcsEventTotalNum`.
  `serialNo` in `InfoList` is the monotone key buffered and reported.
- **Event codes** (`major`/`minor` → `EventKind`): card/fingerprint pass
  (5/1, 5/38…) → `AccessGranted`; failures/expired/blacklist →
  `AccessDenied`; duress → `Duress`; door open/close/forced/held → `Door*`;
  exit button/remote open → `RemoteDoorAction`; tamper → `Tamper`; major 3 →
  `Operation`; major 2 → `Fault`; anything else `Other` with raw codes kept.
- **Push:** no `alertStream` on this model; `httpHosts` (max 2, IPv4 only,
  ports 1024–65535, `parameterFormatType=JSON`) is configured by the worker
  via `PUT /ISAPI/Event/notification/httpHosts/<id>`.
- **Users:** `UserInfo/Record|Modify|Delete|Search|Count` (+`UserInfoDetail`
  for full delete). `employeeNo` ≤ 32 chars; `RightPlan` door 1 template 1.
- **Cards:** `CardInfo/Record|Modify|Delete`. Remote capture:
  `GET /ISAPI/AccessControl/CaptureCardInfo` blocks until a tap.
- **Fingerprints:** write `POST FingerPrintDownload` (fallback
  `FingerPrint/SetUp`), poll `FingerPrintProgress`; read
  `FingerPrintUpload`; delete `FingerPrint/Delete`. Capture:
  `CaptureFingerPrint` → `fingerData` (base64) + quality. ≤10 fingers/user.
- **Door:** `PUT /ISAPI/AccessControl/RemoteControl/door/<n>` with
  `<cmd>open|close|alwaysOpen|alwaysClose</cmd>`.
- **Time:** `/ISAPI/System/time` + `/ISAPI/System/time/ntpServers`. The
  firmware's POSIX zone is **sign-inverted** (`CST-5` = UTC+5); naive event
  timestamps are interpreted in `DeviceConfig.timezone`.
- **Counts:** `UserInfo/Count`, `CardInfo/Count`; fingerprint totals are not
  exposed by the firmware, so `DeviceCounts.fingerprints` stays `None`.

## Logging & diagnostics

`tracing` → stdout plus a rolling file in the state dir
(`tracing-appender`). `CollectDiagnostics` returns the tail of the log,
the config with passwords redacted, buffer stats and per-device statuses.

## Tests

`cargo test -p schoolos-edge` — unit tests (digest auth, XML→JSON, buffer,
code table, timezone handling) plus e2e tests against an in-process mock
ISAPI terminal (digest-verified, serving the real DS-K1T804AMF capability
report from `tests/fixtures/`) and a mock cloud (pair/sync/config/events).
No hardware required.
