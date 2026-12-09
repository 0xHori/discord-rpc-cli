#!/usr/bin/env python3
"""Build the local Discord game catalog from public application metadata."""

import argparse
from collections import Counter
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import tempfile
import unicodedata
from urllib.request import Request, urlopen

SOURCE_URL = "https://discord.com/api/v10/applications/detectable"
MAX_INPUT_BYTES = 64 * 1024 * 1024
MAX_ID = (1 << 64) - 1


def load_response(input_path):
    if input_path is None:
        request = Request(SOURCE_URL, headers={
            "Accept": "application/json",
            "User-Agent": "Mozilla/5.0 (compatible; discord-rpc-cli game catalog)",
        })
        with urlopen(request, timeout=30) as response:
            raw = response.read(MAX_INPUT_BYTES + 1)
    else:
        with input_path.open("rb") as response:
            raw = response.read(MAX_INPUT_BYTES + 1)

    if len(raw) > MAX_INPUT_BYTES:
        raise ValueError("the catalog response exceeds 64 MiB")
    return json.loads(raw)


def display_name(value):
    if not isinstance(value, str):
        raise ValueError("name or alias must be a string")
    # Keep display data usable in a terminal even if the source includes a control character.
    name = "".join(" " if unicodedata.category(char) == "Cc" else char for char in value)
    return name.strip()


def normalize(response):
    if not isinstance(response, list) or not response:
        raise ValueError("expected a non-empty JSON array of detectable applications")

    games = {}
    for index, application in enumerate(response):
        try:
            if not isinstance(application, dict):
                raise ValueError("expected an application object")
            app_id = application.get("id")
            if (
                not isinstance(app_id, str)
                or not app_id.isascii()
                or not app_id.isdecimal()
                or not 1 <= len(app_id) <= 20
                or not 0 < int(app_id) <= MAX_ID
                or app_id.startswith("0")
            ):
                raise ValueError("invalid Discord application ID")
            name = display_name(application.get("name"))
            if not name:
                raise ValueError("empty application name")
            source_aliases = application.get("aliases", [])
            if not isinstance(source_aliases, list):
                raise ValueError("aliases must be a JSON array")

            aliases = []
            seen = {name.casefold()}
            for value in source_aliases:
                alias = display_name(value)
                key = alias.casefold()
                if alias and key not in seen:
                    aliases.append(alias)
                    seen.add(key)

            game = {"id": app_id, "name": name, "aliases": aliases}
            if app_id in games and games[app_id] != game:
                raise ValueError("conflicting records for the same application ID")
            games[app_id] = game
        except ValueError as error:
            raise ValueError(f"record {index + 1}: {error}") from error

    return sorted(games.values(), key=lambda game: (game["name"].casefold(), int(game["id"])))


def write_catalog(output_path, catalog):
    output_path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", dir=output_path.parent, delete=False
        ) as stream:
            temporary = Path(stream.name)
            json.dump(catalog, stream, ensure_ascii=False, indent=2)
            stream.write("\n")
        os.replace(temporary, output_path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=Path("discord-games.json"))
    parser.add_argument("--input", type=Path, help="read a saved Discord JSON response")
    args = parser.parse_args()

    try:
        games = normalize(load_response(args.input))
        catalog = {
            "schema_version": 1,
            "generated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "source": SOURCE_URL if args.input is None else "local-json",
            "games": games,
        }
        write_catalog(args.output, catalog)
    except (OSError, ValueError) as error:
        parser.exit(1, f"Catalog update failed: {error}\n")

    names = Counter(game["name"].casefold() for game in games)
    duplicate_groups = sum(count > 1 for count in names.values())
    print(f"Wrote {len(games)} applications to {args.output} ({duplicate_groups} shared names).")


if __name__ == "__main__":
    main()
