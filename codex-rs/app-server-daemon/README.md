# codex-app-server-daemon

> `codex-app-server-daemon` is experimental and its lifecycle contract may
> change while the remote-management flow is still being developed.

`codex-app-server-daemon` backs the machine-readable `codex app-server`
lifecycle commands used by remote clients such as the desktop and mobile apps.
It is intended for Codex instances launched over SSH, including fresh developer
machines that should expose app-server with `remote_control` enabled.

## Platform support

The daemon supports Linux, macOS, and Windows using platform-specific process
and file-locking primitives. Windows startup requires a non-elevated terminal
whose host permits detached child processes.

Windows automatic attachment requires the canonical socket address to fit the
108-byte AF_UNIX limit (including its terminator). A short junction alias whose
resolved address exceeds that limit falls back to the embedded server. Use a
shorter `CODEX_HOME` to share the daemon; discovery does not trust a mutable alias.

Shared clients use the environment inherited when the daemon started. Opening a
new terminal or clearing variables there does not clear the running daemon's
environment; per-client environment isolation is not provided.
An invocation that sets `CODEX_EXEC_SERVER_URL` skips implicit daemon attachment
so its executor selection is preserved. If an implicitly discovered daemon cannot
initialize the connection, the TUI starts an embedded server instead. Explicit
`--remote` endpoints remain authoritative and report connection failures.

## Commands

```sh
codex app-server daemon start
codex app-server daemon restart
codex app-server daemon update
codex app-server daemon enable-remote-control
codex app-server daemon disable-remote-control
codex app-server daemon stop
codex app-server daemon version
codex app-server daemon bootstrap --remote-control
```

On success, every command writes exactly one JSON object to stdout. Consumers
should parse that JSON rather than relying on human-readable text. Lifecycle
responses report the resolved backend, socket path, local CLI version, and
running app-server version when applicable.

Eligible managed daemons check for updates after five minutes, then hourly by
default. Edit `CODEX_HOME/app-server-daemon/settings.json` to change this:

```json
{
  "remoteControlEnabled": false,
  "shutdownGraceSeconds": 60,
  "updater": { "autoUpdateEnabled": false, "updateIntervalMinutes": 120 }
}
```

Positive minute intervals have no configured cap. `daemon restart` applies the
enabled state; the next updater wait reads a new interval. The preference does
not affect an explicit `codex update` command or `daemon update`. Administrators
can prohibit both automatic and explicit daemon updates through managed
`requirements.toml` (or local MDM policy; cloud-delivered requirements cannot set this flag):

```toml
[features]
daemon_updates = false
```

`daemon update` selects the latest stable release, even with automatic updates
disabled. It also returns pinned or local managed packages to production update
eligibility, preserving the automatic-update preference. Legacy installations
migrate to the dedicated root once the published installer and release support
migration. JSON reports `updated`, `noUpdate`, or `unsupported`, with installed
and running versions. A running daemon restarts, so active or queued work may be
interrupted; a stopped daemon stays stopped. Installer errors return nonzero.
The updater uses saved network settings; CLI `-c` overrides do not reach it.

For all managed app-server shutdowns, including explicit stop and restart and
updater-triggered restarts, `shutdownGraceSeconds` defaults to 60 and accepts
an integer from 0 through 300. Zero forces shutdown immediately after requesting
a graceful exit; the five-minute maximum bounds the wait even if a turn is still
running.

## Bootstrap flow

For a new Linux or macOS machine:

```sh
curl -fsSL https://chatgpt.com/codex/install.sh | sh
$HOME/.codex/packages/standalone/current/codex app-server daemon bootstrap --remote-control
```

On Windows, use a non-elevated PowerShell terminal whose host allows breakaway:

```powershell
irm https://chatgpt.com/codex/install.ps1 | iex
$codexHome = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $HOME '.codex' }
& "$codexHome\packages\standalone\current\bin\codex.exe" app-server daemon bootstrap --remote-control
```

`bootstrap` can use any complete CLI package. If no daemon package is installed,
it copies the invoking package into `CODEX_HOME/packages/app-server-daemon` and
prints an installation message without asking for confirmation. Existing daemon
packages are reused, including legacy installations; a broken selection is not
silently replaced. A bare executable cannot supply a new installation.

It records the daemon settings under `CODEX_HOME/app-server-daemon/`, starts app-server as a
pidfile-backed detached process. It launches a detached updater loop when
automatic updates are enabled, the installer selected the stable `latest`
channel, and the managed binary supports the updater command.

## Installation and update cases

New daemons use `CODEX_HOME/packages/app-server-daemon/current/bin/codex`
(`codex.exe` on Windows). The package contains the executable and its helpers.
Daemon-only installer updates leave the user's CLI command and shell setup alone.

Previously launched legacy daemons retain `CODEX_HOME/packages/standalone/current`,
including its flat binary layout when present. Starts and scheduled updates keep
using that location. An explicit production update prepares and validates a
compatible dedicated package before stopping the legacy updater and daemon,
selecting the new package, and restarting only a previously running daemon.
The old CLI package files and selection remain unchanged.

| Situation                                                                                       | What starts                                                            | Does this daemon fetch new binaries?                                      | Does a running app-server eventually move to a newer binary on its own?                                                                       |
| ----------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- | ------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| Latest-channel installer has run; `start` or `bootstrap` is used with automatic updates enabled | Managed binary and detached updater when supported                     | When supported, the platform's installer runs on the configured cadence.  | When supported, the running server restarts with the new binary before the updater replaces itself.                                           |
| Installer selected an explicit release; `bootstrap` is used                                     | Managed binary only                                                    | No; the selected release stays pinned.                                    | No; an explicit restart uses the selected binary.                                                                                             |
| Another tool updates the managed binary                                                         | A fresh start or explicit restart uses it; a running server is reused. | Yes, when a latest-channel updater is running, on the configured cadence. | An updater that was running through the change compares binary contents on its next successful installer pass and refreshes the server first. |

### Managed packages

For dedicated and retained legacy daemon installations:

- lifecycle commands use the selected daemon package, regardless of the invoking
  CLI version; they do not implicitly replace an existing package
- `bootstrap` is supported
- managed `start`, `restart`, and `bootstrap` ensure a single detached pid-backed
  updater loop only when automatic updates are enabled for a stable latest-channel
  release whose managed binary supports the updater command
- the installer records the latest-channel selection alongside `current`;
  selecting an explicit release clears it, even if that version is currently
  latest. The updater checks the selection again while holding the install lock
  so an in-flight update cannot override a new pin
- installs made before the installer recorded channel selections need one new
  `latest` installation to opt into automatic updates; until then the daemon
  continues to serve app-server without updating the selected release
- after a successful refresh, if app-server is running and the managed binary
  contents changed, the updater restarts app-server with that binary first and
  only then replaces its own process image
- the updater loop is not reboot-persistent; a managed start after reboot
  starts it again

### Out-of-band updates

This daemon does not watch arbitrary executable files for replacement. If some
other tool updates the managed binary path:

- an updater that was already running notices a changed managed
  binary on its next successful scheduled installer pass; if
  app-server is running, it refreshes app-server first and then refreshes itself
  once that replacement starts successfully
- if the updater was absent during a same-version binary replacement, a later
  managed start recovers it but cannot infer the running server's previous
  executable identity; use `codex app-server daemon restart` to refresh the server

## Lifecycle semantics

`start` is idempotent and returns after app-server is ready to answer the normal
JSON-RPC initialize handshake on the Unix control socket.

`restart` stops any managed daemon and starts it again.

`enable-remote-control` and `disable-remote-control` persist the launch setting
for future starts. If a managed app-server is already running, they restart it
so the new setting takes effect immediately.

Top-level `codex remote-control start` enables and persists remote control for
the managed daemon, overriding a saved disabled value. It starts or bootstraps
the daemon as needed. Plain `codex remote-control` uses the managed daemon when
eligible; `codex remote-control --no-daemon` runs a separate foreground server.
`codex remote-control stop` stops the managed daemon without clearing its saved
remote-control preference.
`daemon start` and `daemon restart` use that saved preference. `daemon bootstrap`
sets it according to `--remote-control` (disabled when omitted).

`stop` sends a graceful termination request first, then force-terminates the
process after the configured grace window if it is still alive.

All mutating lifecycle commands are serialized per `CODEX_HOME`, so a concurrent
`start`, `restart`, `enable-remote-control`, `disable-remote-control`, `stop`,
or `bootstrap` does not race another in-flight lifecycle operation.

## State

The daemon stores its local state under `CODEX_HOME/app-server-daemon/`:

- `settings.json` for remote-control launch settings and updater preferences
- `app-server.pid` for the app-server process record
- `app-server-updater.pid` for the pid-backed standalone updater loop
- `daemon.lock` for daemon-wide lifecycle serialization

## Source CLI daemon ownership (opt-in)

A source CLI launcher can opt into a patched managed backend by exporting
`CODEX_SOURCE_UPDATE_COMMAND` (an updater executable path) and
`CODEX_SOURCE_UPDATE_KIND=cli` (omitting the kind also selects CLI for compatibility
with command-only TUI launchers). It also exports `CODEX_SOURCE_CLI_ROOT`, the
absolute source CLI installation root. Older launchers may instead provide a
readable JSON `CODEX_SOURCE_UPDATE_CONFIG` containing `cli.install_root`;
`~/` in that setting is resolved through `HOME`. No user-specific path is built
into the daemon. `CODEX_HOME`, sockets, settings, and thread/history storage
remain global and unchanged.

In this mode, startup validates the complete canonical bundle selected by the
source CLI's `current` link: `source-build.json`, the package manifest, executable
version/platform, required helpers, and daemon updater support. A read-only
`daemon version` capability handshake with `CODEX_SOURCE_DAEMON_PROBE=1` also
requires this source daemon patch; an older patched CLI with a stock-only updater
is rejected. The handshake returns the fixed diagnostic
`CODEX_SOURCE_DAEMON_CAPABILITY=1` without probing or starting any daemon in a
supporting binary. The daemon owns
`CODEX_HOME/packages/app-server-daemon/source-current`, which points at that
bundle. `source-previous` retains the previous source selection for rollback.
Source selection leaves stock `current` pointers and unrelated installs alone;
it does not copy or overwrite the CLI launcher. The source updater owns CLI
promotion and its independent `previous` pointer.

Both explicit daemon updates (including `--from-cli`) and scheduled checks call
`CODEX_SOURCE_UPDATE_COMMAND cli` directly. They never fetch or execute a stock
installer, even when the version has not changed. The source updater remains
responsible for discovering the latest release, merging all configured local
patches, validating the build, and using its last working patched Codex to repair
conflicts. Only a successful command with a validated bundle can advance the
daemon pointer. Command/validation failure preserves it and does not restart a
daemon. Restart failure restores the prior source pointer and attempts to bring
back the previously running source binary if no server survives. A stopped
daemon remains stopped. After an interrupted takeover, the retained
`source-previous` bundle is available and a source update can be retried.

Daemon updates compare executable contents and canonical release identities,
so a patch rebuild at the same version can refresh the backend. Before stopping
it, they enumerate all loaded threads across pages, including agent threads,
and wait while any turn is active (including approval/input waits). Failure to
verify idleness leaves the server running. Once shutdown begins, launch and PID
publication complete without cancellation; the normal shutdown grace window
still applies to work arriving after the idle check. Saved launch features,
remote-control settings, and managed thread recovery are retained.

Normal `codex agents` startup checks the running daemon's executable identity.
It refuses to silently attach to an old stock backend or an unverifiable process.
If an older daemon is already active, finish its work, then run from the source
launcher:

```sh
codex app-server daemon update
# Or, after finishing work, explicitly restart once:
codex app-server daemon restart
```

The update waits for busy turns; the explicit restart uses the usual graceful
restart contract. Legacy PID records remain discoverable during takeover. Obsolete stock updater
workers are stopped at source startup refusal or before a source build begins,
so they cannot install stock releases while app-server finishes active work.
Existing threads continue using the same `CODEX_HOME` and recovery state.

`CODEX_SOURCE_UPDATE_KIND=desktop` bypasses CLI source routing entirely. Desktop
source builds and promotion remain owned by the desktop updater. Without CLI
source opt-in, all stock installation, pinning, and update behavior described
above is preserved. The source updater only writes its own installation and
launcher; it never directly manipulates a running daemon.
