# Changelog

## v0.3.0

- Search the bundled game catalog by title or alias and start Rich Presence
  with `games run` by title or Discord Application ID.
- Rotate through multiple games with `games cycle`. Set the interval with
  `--interval` and repeat the list with `--repeat`.
- Start a JSON playlist directly with `games cycle --file`. The CLI validates
  all IDs before opening Discord IPC. A Python script splits the full catalog
  into smaller files for playlists.
- Keep the previous IPC connection open until Discord acknowledges the next
  activity during a normal switch, avoiding an explicit clear between games.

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
