# Local Codex patch stack

This branch carries the local patches rebased onto `rust-v0.180.0`. Upstream
commits retain their authors; local commits use
`13steinj <13steinj@users.noreply.github.com>`.

The CLI adds `/provider`. In an idle chat, choose **Use … for this chat** to
continue with a configured provider while keeping the thread ID, readable
conversation, tools, and permissions. The destination selects a suitable model
and resets provider-specific model settings. Private reasoning is cleared;
provider-encrypted data without a readable representation cannot be transferred.
The new choice survives navigation, unload/reload, and restart. Changing the
default for new chats is a separate action. This operation is also exposed as
`thread/provider/update` by the shared app-server.

The remaining patches ignore enterprise-managed requirements and route CLI
and desktop updates through source builds and the complete local patch stack.
Manual and scheduled source daemon updates use the source updater, detect
same-version binary changes, wait for active turns, and retain rollback.
A source frontend rejects a stock backend rather than silently using it.

## Patched version label

`codex --version` prints `codex-cli 0.180.0 (13steinj patched)`.
Interactive headers, `/status`, and the human-readable `exec` banner carry the
same label. Hide that presentation for one invocation with
`codex --hide-patch-info --version` or `codex --hide-patch-info agents`.
`CODEX_HIDE_PATCH_INFO=1 codex --version` (or an exported variable) also hides it.
This only changes the displayed label; all patches remain active and structured
build provenance remains available. Source update checks use the plain release
version automatically.

## Patch distribution

- `core.bundle` seeds seven versioned CLI patch refs. It requires the upstream
  `rust-v0.180.0` commit and excludes this directory to avoid recursive bundles.
- `wrapper.bundle` carries the complete desktop-wrapper delta as one clean
  commit on `52c01e85ed062a1faa7a0a232a64f3baebf09263`.
- `wrapper.patch` is its reviewable cumulative diff.
- `source_update.py` and its tests are the shared source-update driver.
- `config.example.json` and `environment.example` show configuration.

The wrapper is based on https://github.com/ilysenko/codex-desktop-linux and
is distributed under its MIT license, reproduced in `LICENSE.desktop-wrapper`.
Its repository has no current stable GitHub release; source updates pin the
latest main commit. Desktop payloads still come from OpenAI's signed stable APT
repository, and the bundled core's exact version selects its source tag.
The current signed desktop uses `rust-v0.180.0-alpha.5.1`.

## Use the source updater

Requires Git, Rust/rustup, Python 3.11+, Node/npm, Zsh, and the native build
dependencies. Copy the driver and both bundles into
`~/.local/lib/codex-source-update/`, make the driver executable, and link it as
`~/.local/bin/codex-source-update`. Copy the sample configuration into
`~/.config/codex-source-update/config.json`, replace every `/home/you` with your
absolute home path, and copy `environment.example` to the configured environment
file. Use `{ "enabled": [] }` for the initial feature configuration.

Bootstrap the known patch base before following newer releases:

```zsh
codex-source-update cli --tag rust-v0.180.0
codex-source-update cli
codex-source-update cli --check-only
```

If a target cannot compile, the updater pins the last validated patched release
for conflict repair and final validation. Existing installations are promoted
only after successful build and verification. Add later patches to the registry
with their upstream base and refresh the portable bundles.

For first adoption of a stock shared daemon, finish active work and run:

```zsh
codex app-server daemon update
```

This uses the source updater and waits for busy turns. `codex agents --no-daemon`
uses the patched embedded backend while shared-daemon adoption is pending.
After loading the patched frontend once, `/provider` does not require restarting
`codex agents` or creating another chat.

Desktop updates remain independent:

```zsh
codex-source-update desktop
```

The native update manager must configure `source_update_command` to the shared
driver. Community has a distinct package identity and can coexist with the
official app. The maximal compatible feature selection enables profile
isolation and excludes conflicting alternatives. Installing the native package
requires normal administrator authentication.

The default repair model is `gpt-6.1-sol`, medium effort, full access.
`CODEX_PATCH_FAST=1` requests priority routing; `CODEX_PATCH_SERVICE_TIER` can
select an explicit tier. Exported values override the environment file.

## Validation

The new functionality passed 7 core migration tests, 3 two-provider app-server
integration cases, 17 scoped TUI tests, and 5 daemon source-update checks.
The daemon integration also passed its 95-test suite; the native wrapper passed
144 updater tests and 28 source-driver tests. Protocol fixtures and regenerated
Python API types were checked. Source builds include the native V8 build.

The version label passed 8 CLI parser tests and 42 targeted header tests.
Production checks verified the default label, both flag orders, the environment
variable, the `exec` banner, and the interactive header without a GUI.

Source starts retain a healthy selected updater worker, including when an older
frontend calls into the daemon. Updater PID records carry a launch fingerprint.
Reconnect attempts record their stage and I/O/JSON categories without secrets.
After reconnect gives up at two minutes, use Ctrl+R to retry or reopen the CLI.
Use `codex app-server daemon version` to distinguish a failed client from a
nonresponsive daemon; `codex agents --no-daemon` temporarily uses the embedded
backend. The original trigger for the observed disconnects remains unconfirmed.

The worker fix passed all 95 daemon tests; all 8 active reconnect tests passed.
The isolated runtime check kept both PIDs unchanged across three healthy starts.
