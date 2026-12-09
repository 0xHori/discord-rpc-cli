# discord-rpc-cli

A Linux CLI for publishing Discord Rich Presence through the desktop client's
local IPC socket. You can run an activity in the foreground or keep a profile
running in the background and switch profiles from another terminal.

Rich Presence is the activity shown on your Discord profile. Discord manages
your account's custom text status separately. The CLI uses a numeric Discord
Application ID from the [Developer Portal](https://discord.com/developers/applications)
and needs no bot token or client secret.

## Requirements

- Linux and a Discord desktop client in the same user session.
- Rust 1.89 or newer and Cargo to build from source.

The CLI searches the absolute `XDG_RUNTIME_DIR`, or `/run/user/<uid>` if it is
unset or relative. It checks `discord-ipc-0` through `discord-ipc-9` in the
runtime directory first, then in its `app/com.discordapp.Discord` subdirectory
for the Flathub package.

## Install

### Build from source

```bash
git clone https://github.com/0xHori/discord-rpc-cli.git
cd discord-rpc-cli
cargo build --release --locked
```

The binary is at `target/release/discord-rpc-cli`. To install it on your PATH,
use `cargo install --path . --locked` and add Cargo's binary directory (usually
`~/.cargo/bin`) to your PATH. To remove this copy, use
`cargo uninstall discord-rpc-cli`.

### Install from a GitHub Release

Download a Linux x86_64 archive and its matching `.sha256` file from
[GitHub Releases](https://github.com/0xHori/discord-rpc-cli/releases), with both
files in the same directory. Run the install script from the checkout. Replace
the example filename with the downloaded one.

```bash
bash scripts/install.sh ~/Downloads/discord-rpc-cli-v0.3.0-x86_64-unknown-linux-gnu.tar.gz
```

The installer checks the checksum, ELF architecture, build metadata, and
executable version. It installs to `~/.local/bin` by default. Run it with
`--replace` to update an existing copy. Use `bash scripts/uninstall.sh` to
remove the managed binary.

## Run an activity

Create or select an application in the Developer Portal and copy its
**Application ID** from **General Information**. Replace the sample ID below
with yours.

```bash
discord-rpc-cli 123456789012345678 300 --details "Survival" --state "Building a base"
```

A foreground session lasts 60 seconds by default. Pass a positive duration in
seconds or use `--forever` to run until interrupted. The duration includes time
spent connecting and retrying. A timed session exits with an error if Discord
never acknowledges publication before the duration expires. Press Ctrl+C to
clear the activity and close the connection.

`discord-rpc-cli rpc-test APP_ID [seconds] [options]` is also supported. Run
`discord-rpc-cli --help` for images and tooltips, buttons, timestamps, party
options, and scheduled updates. An RPC acknowledgement confirms that Discord
accepted the request. Check your Discord profile to verify how it displays.

## Look up a game ID

The CLI includes a snapshot of Discord's detectable-applications catalog.
Search by title or alias, then run an activity by exact title or Application ID.

```bash
discord-rpc-cli games search "minecraft"
discord-rpc-cli games show 1445160676522856458
discord-rpc-cli games run "Grand Theft Auto VI" 300
```

The search lists the title and ID for each match, including distinct
applications with the same title. Exact names and aliases appear before
prefix and substring matches. Add `--json` to return an array from
`games search` or a single application object from `games show`.

`games run` accepts a numeric Application ID, an exact title, or an exact
alias. Title and alias matching ignore letter case, with titles taking
priority. If several applications match, the command prints their IDs and
asks you to choose one. The activity uses the game's Application ID and an
elapsed timer. By default it lasts 60 seconds. Use `--forever` to keep it
running until Ctrl+C.

Use `games cycle` to publish a sequence of at least two Application IDs.
Each entry gets 10 seconds by default after Discord acknowledges it.
The CLI keeps the current connection open until Discord acknowledges the
next activity, then closes the previous connection. It sends an explicit
clear when the sequence finishes or is interrupted.

```bash
discord-rpc-cli games cycle 1445160676522856458 1402418491272986635 1410791091501928458
```

Override the duration with `--interval SECONDS`. Add `--repeat` to start
again from the first ID after the last entry. Press Ctrl+C to end the sequence
and clear the current activity.

### Cycle through a JSON playlist

Use the Python 3 script from the repository root to create smaller copies of
the bundled catalog. Run a playlist with the CLI binary.

```bash
(
  set -e
  cargo build --release --locked
  python3 scripts/game-playlists.py split "$HOME/discord-game-playlists" --size 100
  ./target/release/discord-rpc-cli games cycle --file "$HOME/discord-game-playlists/games-0001.json" --interval 10
)
```

`split` requires a new output directory. It preserves the catalog's order and
copies each game's complete JSON entry. `--size` sets the maximum games per
file (default 100, minimum 3). Each file has at least two entries. The source
catalog stays intact. Use `--catalog PATH` to split a different snapshot.

`games cycle --file` reads a version 1 JSON playlist and validates its
Application IDs before connecting to Discord. IDs must be strings containing
digits. The CLI uses them in file order and plays the file once by default.
Add `--repeat` to loop until Ctrl+C.

## Save a profile
```bash
discord-rpc-cli profile create minecraft 123456789012345678
discord-rpc-cli profile edit minecraft
discord-rpc-cli profile run minecraft --state "Exploring"
```

The profile directory is `$XDG_CONFIG_HOME/discord-rpc-cli/profiles` when
`XDG_CONFIG_HOME` is absolute. The fallback is
`~/.config/discord-rpc-cli/profiles`. Each profile is a TOML file. The following example goes in
`profiles/minecraft.toml`.

```toml
schema_version = 1
application_id = "123456789012345678"
duration_seconds = 120

[activity]
details = "Survival"
state = "Building a base"
large_image = "minecraft"
large_text = "Minecraft"

[[activity.buttons]]
label = "Project page"
url = "https://example.com"
```

Use a Rich Presence asset key from the selected application for
`large_image` or `small_image`. The global settings file `config.toml` sits
next to the `profiles/` directory. This example sets the default profile and
shared settings.

```toml
schema_version = 1
default_profile = "minecraft"

[defaults]
duration_seconds = 60

[defaults.activity]
state = "Playing"
```

CLI options override the profile, and profile values override global defaults.
Use `discord-rpc-cli --profile` to run the default profile. Use
`profile list`, `profile show NAME`, `profile edit NAME` and
`profile delete NAME` to manage profiles. `config migrate` and
`profile migrate NAME` upgrade older files and create a backup when they
change a file.

`profile show NAME` omits the `activity.secrets` section. Use
`profile show NAME --show-secrets` when you explicitly need the original file.

### Validate and preview a profile

```bash
discord-rpc-cli profile validate minecraft
discord-rpc-cli profile preview minecraft 120 --state "Exploring"
```

Both commands accept the same duration and activity options as
`profile run NAME`. They load the saved profile, apply defaults and CLI
overrides, and check the result without connecting to Discord.

`profile preview` prints JSON with the application ID, session duration,
activity payload and any replacement scheduled with `--update-after`. A
`null` duration indicates `--forever`. A `null` start timestamp stands for
the automatic session start. Explicit timestamps are shown as configured.
The JSON omits activity secrets from the initial and replacement payloads.

### Copy a profile and change the default

```bash
discord-rpc-cli profile clone minecraft minecraft-build
discord-rpc-cli profile default minecraft-build
```

`profile clone SOURCE TARGET` copies the saved TOML and refuses to overwrite an
existing profile. The clone includes any saved activity secrets. Run
`profile default` to print the selection or `profile default --clear` to remove
it. Set another default or clear it before deleting the selected profile.

### Remove inherited fields and set a timer

Place `unset` at the top level of a profile. It removes the listed fields from
global defaults before applying the profile's own activity values.

```toml
schema_version = 1
application_id = "123456789012345678"
unset = ["large_image", "large_text", "state"]

[activity]
details = "Building"

[activity.timer]
mode = "countdown"
seconds = 300
```

Fields include `details`, `state`, `large_image`, `large_text`, `small_image`,
`small_text`, `instance`, `buttons`, `timer`, `timestamps`, `party` and
`secrets`. You can also remove an individual member such as `timestamps.end`,
`party.size`, or `secrets.join`. On the command line, repeat `--unset FIELD` as
needed, for example when running or previewing a profile.

Set `[activity.timer]` in a saved profile or `[defaults.activity.timer]` in
`config.toml` to choose elapsed time (`mode = "elapsed"`), a countdown
(`mode = "countdown"` with positive `seconds`), or no timer (`mode = "none"`).
The CLI forms are `--timer elapsed`, `--timer countdown SECONDS`, and
`--timer none`. A timer mode and explicit start/end timestamps are mutually
exclusive. Use `unset = ["timestamps"]` or `--unset timestamps` to remove
inherited timestamps when choosing a mode.

The countdown is relative to the start of the session and does not change how
long a foreground session runs. A reconnect keeps that start time. In previews,
`timer` describes the selected mode and a countdown's `end: null` stands for
the timestamp that will be calculated at runtime. Profiles without a mode keep
their existing timestamp behavior.

## Leave an activity running in the background

Create a second profile named `minecraft-build` with the same Application ID
before trying the switch below.

```bash
discord-rpc-cli start minecraft
discord-rpc-cli control STATUS
discord-rpc-cli switch minecraft-build
discord-rpc-cli control CLEAR
discord-rpc-cli stop
```

The worker runs until stopped. A profile's foreground duration does not apply
to it. It retries temporary Discord connection failures with exponential
backoff. `status` shows the worker PID and profile. `control STATUS` also
shows the activity state.

| State | Meaning |
| --- | --- |
| `pending` | The worker is waiting to publish or confirm the current activity. |
| `active` | Discord acknowledged the current activity on the live connection. |
| `clear-pending` | The worker requested or queued a clear and is awaiting confirmation. |
| `cleared` | The worker has no pending activity to publish or clear. |

Use `discord-rpc-cli status --json` for scripts. Its stdout is one JSON object
with `running` (boolean), `pid` (integer), `profile` (string), `activity`
(one of the states above), and `log_path` (string). When the worker is stopped,
`running` is false and `pid`, `profile`, and `activity` are null.
The `background status --json` alias returns the same result.

Both forms of `status` and the `doctor` command return exit code 0 when the
query succeeds, 1 when it fails, and 2 for invalid arguments or settings.
A stopped worker is a successful status query. Errors are written to stderr.

`switch NAME` switches profiles in the current worker. With the same
Application ID, it updates the current session and retains its start time.
With a different Application ID, it clears the previous activity and opens
a new session. If Discord is disconnected, the worker queues the switch and
clears the old activity on reconnect before publishing the new one.
`switch NAME --json` and `control SWITCH NAME` both
return a JSON object with `profile` and `state`. The state is `confirmed`
after Discord acknowledges an update, or `queued` when publication is pending.

`control UPDATE NAME` switches between profiles with the same Application ID
and keeps the automatic timer. A reconnect also keeps that timer. Use
`control START NAME` after clearing, or `restart [NAME]` to start a new
session with a fresh timer. `control RESTART [NAME]` starts a new session in
the same worker. With no name, either restart command uses the current profile.
A profile's explicit start timestamp takes precedence over the automatic timer.

`control CLEAR` leaves the worker running. If the clear is unconfirmed, check
`control STATUS` and retry as needed. `stop` and `control STOP` shut down the
worker. For a foreground process, `clear PID` requests shutdown from the
publishing process. The worker log is at
`${XDG_RUNTIME_DIR}/discord-rpc-cli/runtime.log` or the matching
`/run/user/<uid>` location.

## Troubleshooting

Run `discord-rpc-cli doctor` to see the runtime directory and discovered
socket paths. Add your Application ID to check the handshake without sending
`SET_ACTIVITY`:

```bash
discord-rpc-cli doctor 123456789012345678
```

Set `DISCORD_RPC_SOCKET` to an absolute path to select one socket explicitly.
This disables automatic discovery and works with foreground sessions,
`doctor`, and background workers started with the variable set.
An existing worker keeps its original environment.

- **IPC socket missing or permission denied.** Start Discord in the same user
  session and check the runtime directory for a `discord-ipc-*` socket. Run the
  CLI as the same user as Discord.
- **Discord rejects the activity.** Verify the Application ID and that image
  asset keys belong to that application. The CLI reports the numeric RPC error
  code when Discord supplies it. The response body and message are omitted
  because Discord can echo activity fields.
- **The worker is running and activity is pending.** Check
  `control STATUS` and the log path printed by `status`. Verify Discord is
  running and responsive.

## Generate the game catalog

Use Python 3 to fetch Discord's public detectable-applications list and build a
JSON catalog for inspection.

```bash
python3 scripts/update-game-catalog.py --output discord-games.json
```

The catalog has a schema version, a generation timestamp, a source, and a
`games` array. Each game has a string `id`, a `name`, and an `aliases` array.
Names can repeat across distinct IDs. Use `--input PATH` to import a saved JSON
response from the same endpoint. The endpoint may contain applications beyond
games. The importer does not use Discord account credentials or browser logs.

## Development checks

Run these commands from the repository root. The installer test uses the
release binary produced by the build.

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
archive="$(bash scripts/package-release.sh)"
bash tests/test_install.sh "$archive"
```

The packaging script builds the Linux x86_64 GNU target and writes a release
archive and its SHA-256 file to `dist/`. Pass an explicit output directory to
choose a different location. CI on the release branch packages on Ubuntu
24.04 and uploads the tested archive and checksum.

## License

[MIT](LICENSE)
