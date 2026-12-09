# Changelog

## v0.2.0

- Save reusable TOML profiles with global defaults, validation and a redacted JSON
  preview. Copy profiles, choose a default and remove inherited fields.
- Run Rich Presence in the background and switch profiles with `switch`.
  The JSON response distinguishes a confirmed update from a queued switch.
- Choose elapsed time, a countdown or no timer. A reconnect preserves the
  session start.
- Diagnose Discord IPC with `doctor`. Socket discovery checks the standard
  runtime directory and the Flathub path, with an explicit path override.
- Read worker state through `status --json`. Clear requests track confirmation
  and can be retried after a missing acknowledgement.
- Check Rust 1.89 compatibility in CI. Linux x86_64 release archives include a
  SHA-256 checksum and are exercised by the installer tests.
