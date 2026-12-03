# discord-rpc-cli

A lightweight Discord Rich Presence command-line client for Linux, implemented in Rust and communicating with the Discord desktop client through its local IPC socket.

## Features

- Connects to the Discord desktop client's Unix-domain IPC socket.
- Performs the Discord RPC handshake and waits for the `READY` event.
- Sends `SET_ACTIVITY` and waits for Discord's nonce acknowledgement.
- Keeps the activity active for a requested duration.
- Responds to Discord IPC `PING` frames with `PONG`.
- Detects IPC disconnects and retries transient connection failures with bounded exponential backoff.
- Handles `Ctrl+C` by clearing the activity and closing the IPC connection gracefully.
- Provides `--help` and `--version`.

The current implementation sets an activity start timestamp. It does not expose CLI options for a custom activity name, details, state, images, buttons, or party information.

## Requirements

- Linux.
- A running Discord desktop client in the same logged-in user session.
- Rust stable toolchain with Cargo (Rust 1.85 or newer; the project uses Rust edition 2024).

Discord must be running locally. This client connects to the Discord IPC socket; it does not connect to Discord's Gateway or use a bot token.

## Get a Discord Application ID

1. Open the [Discord Developer Portal](https://discord.com/developers/applications).
2. Create an application, or select an existing application.
3. Open its **General Information** page.
4. Copy the **Application ID**.

Use the Application ID as the first positional argument. Do not use a bot token or client secret.

## Build from source

```bash
git clone https://github.com/0xHori/discord-rpc-cli.git
cd discord-rpc-cli

cargo build --release
```

The executable is created at:

```text
target/release/discord-rpc-cli
```

To install it into Cargo's binary directory (normally `~/.cargo/bin`):

```bash
cargo install --path . --locked
```

Make sure `~/.cargo/bin` is in your `PATH`.

To uninstall a Cargo-installed copy:

```bash
cargo uninstall discord-rpc-cli
```

## Install from a GitHub Release

Download the Linux x86_64 release archive and its `.sha256` file
from the [GitHub Releases](https://github.com/0xHori/discord-rpc-cli/releases) page.

Verify the downloaded archive:

```bash
sha256sum -c discord-rpc-cli-v0.1.0-x86_64-unknown-linux-gnu.tar.gz.sha256
```

Install into `~/.local/bin`:

```bash
git clone https://github.com/0xHori/discord-rpc-cli.git
cd discord-rpc-cli

bash scripts/install.sh   ~/Downloads/discord-rpc-cli-v0.1.0-x86_64-unknown-linux-gnu.tar.gz
```

For the managed installation scripts, clone the repository and run:

```bash
bash scripts/install.sh \
  ~/Downloads/discord-rpc-cli-v0.1.0-x86_64-unknown-linux-gnu.tar.gz
```

To update an existing managed installation, explicitly use `--replace`:

```bash
bash scripts/install.sh --replace \
  ~/Downloads/discord-rpc-cli-v0.1.0-x86_64-unknown-linux-gnu.tar.gz
```

To uninstall:

```bash
bash scripts/uninstall.sh
```

The installer verifies the archive checksum, Linux architecture, ELF binary,
release metadata and executable version before installation. It does not
require root privileges.

## Usage

```text
discord-rpc-cli <application-id> [seconds]
discord-rpc-cli rpc-test <application-id> [seconds]
```

Examples:

```bash
# Start the activity for the default duration (60 seconds)
discord-rpc-cli YOUR_APPLICATION_ID

# Start the activity for five minutes
discord-rpc-cli YOUR_APPLICATION_ID 300

# Use the explicit RPC test command form
discord-rpc-cli rpc-test YOUR_APPLICATION_ID 60
```

The duration must be a positive integer number of seconds. The `rpc-test` form is an alternate command syntax supported by the current CLI parser.

### Options

```text
-h, --help      Print help
-V, --version   Print version
```

## Runtime behavior

- The client searches for `discord-ipc-0` through `discord-ipc-9` inside `XDG_RUNTIME_DIR`.
- If `XDG_RUNTIME_DIR` is not set, it falls back to `/run/user/<uid>`.
- Transient IPC failures are retried up to the configured retry limit, using exponential backoff capped at eight seconds.
- If the requested activity duration expires before a connection is established, the finite session ends normally.
- Press `Ctrl+C` to request graceful activity clearing and IPC shutdown.
- Discord must remain running and responsive for the activity to be acknowledged and maintained.

## Troubleshooting

**Discord IPC socket was not found**

Start the Discord desktop client in the same Linux user session, then retry. Check that `XDG_RUNTIME_DIR` points to the current user's runtime directory and that a `discord-ipc-*` socket exists there.

**Permission denied**

Run the CLI as the same user that runs Discord. Do not use `sudo`; a different user context may not be able to access the desktop session's IPC socket.

**Connection or acknowledgement timeout**

Check that Discord is running and responsive. Restart Discord if its local IPC endpoint is stale, then run the command again.

**Invalid Application ID**

Use the numeric Application ID from the Discord Developer Portal. Do not use a bot token, client secret, or application name.

## Development checks

Run the local project checks from the repository root:

```bash
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```

## Project status

This repository is under active development. The CLI currently implements a minimal timestamp-based Rich Presence session over Discord IPC. Check the repository's [releases](https://github.com/0xHori/discord-rpc-cli/releases) for published release artifacts.

## License

This project is licensed under the MIT License. See the [LICENSE](LICENSE) file for details.
