#!/usr/bin/env python3
"""Split the bundled game catalog and cycle through a selected JSON file."""

import argparse
import json
import os
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
CATALOG = ROOT / "assets" / "discord-games.json"
BINARY = ROOT / "target" / "release" / "discord-rpc-cli"


def load_catalog(path):
    with path.open(encoding="utf-8") as stream:
        catalog = json.load(stream)
    if not isinstance(catalog, dict) or catalog.get("schema_version") != 1:
        raise ValueError(f"{path}: expected a game catalog with schema_version 1")
    games = catalog.get("games")
    if not isinstance(games, list) or len(games) < 2:
        raise ValueError(f"{path}: expected at least two entries in games")
    for index, game in enumerate(games, start=1):
        app_id = game.get("id") if isinstance(game, dict) else None
        if not isinstance(app_id, str) or not app_id.isascii() or not app_id.isdecimal():
            raise ValueError(f"{path}: entry {index} must have an ID string with ASCII digits")
    return catalog


def split_catalog(path, output, size):
    catalog = load_catalog(path)
    games = catalog["games"]
    batches = [games[start:start + size] for start in range(0, len(games), size)]
    if len(batches[-1]) == 1:
        batches[-1].insert(0, batches[-2].pop())

    # Require a fresh directory so a repeated split cannot mix old and new batches.
    output.mkdir(parents=True)
    for index, batch in enumerate(batches, start=1):
        destination = output / f"games-{index:04d}.json"
        with destination.open("x", encoding="utf-8") as stream:
            json.dump({**catalog, "games": batch}, stream, ensure_ascii=False, indent=2)
            stream.write("\n")
    print(f"Wrote {len(batches)} playlists for {len(games)} games to {output}")


def run_playlist(path, interval, repeat):
    catalog = load_catalog(path)
    if not BINARY.is_file():
        raise ValueError(f"{BINARY} is missing. Run cargo build --release --locked first.")
    command = [str(BINARY), "games", "cycle", "--interval", str(interval)]
    if repeat:
        command.append("--repeat")
    command.extend(game["id"] for game in catalog["games"])
    os.execv(BINARY, command)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    split = commands.add_parser("split", help="copy the catalog into smaller JSON files")
    split.add_argument("output", type=Path, help="new directory for the generated files")
    split.add_argument("--catalog", type=Path, default=CATALOG, help="source catalog")
    split.add_argument("--size", type=int, default=100, help="maximum games per file (default: 100)")
    run = commands.add_parser("run", help="cycle through one JSON file in its listed order")
    run.add_argument("playlist", type=Path)
    run.add_argument("--interval", type=int, default=10, help="seconds per game (default: 10)")
    run.add_argument("--repeat", action="store_true", help="loop until Ctrl+C")

    options = parser.parse_args()
    if options.command == "split" and options.size < 3:
        split.error("--size must be at least 3")
    if options.command == "run" and options.interval < 1:
        run.error("--interval must be positive")
    try:
        if options.command == "split":
            split_catalog(options.catalog, options.output, options.size)
        else:
            run_playlist(options.playlist, options.interval, options.repeat)
    except (OSError, ValueError) as error:
        parser.exit(1, f"Error: {error}\n")


if __name__ == "__main__":
    main()
