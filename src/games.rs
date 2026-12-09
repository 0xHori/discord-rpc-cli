use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::{CliOptions, DiscordConnection, SocketPaths};

const BUNDLED_CATALOG: &str = include_str!("../assets/discord-games.json");
const DEFAULT_CYCLE_INTERVAL: u64 = 10;
const USAGE: &str = "Usage:
  discord-rpc-cli games search QUERY [--json]
  discord-rpc-cli games show ID [--json]
  discord-rpc-cli games run NAME_OR_ID [SECONDS|--forever]
  discord-rpc-cli games cycle [--interval SECONDS] [--repeat] ID ID [ID ...]
  discord-rpc-cli games cycle [--interval SECONDS] [--repeat] --file PATH";

#[derive(Deserialize)]
struct Catalog {
    schema_version: u32,
    games: Vec<Game>,
}

#[derive(Deserialize, Serialize)]
struct Game {
    id: String,
    name: String,
    aliases: Vec<String>,
}

impl Catalog {
    fn load() -> io::Result<Self> {
        let catalog: Self = serde_json::from_str(BUNDLED_CATALOG).map_err(io::Error::other)?;
        if catalog.schema_version != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unsupported game catalog schema",
            ));
        }
        Ok(catalog)
    }

    fn search(&self, query: &str) -> Vec<&Game> {
        let query = query.to_lowercase();
        let mut matches: Vec<_> = self
            .games
            .iter()
            .filter_map(|game| game.rank(&query).map(|rank| (rank, game)))
            .collect();
        // Keep the bundled name-and-ID order among equally good matches.
        matches.sort_by_key(|&(rank, _)| rank);
        matches.into_iter().map(|(_, game)| game).collect()
    }

    fn resolve_exact(&self, query: &str) -> io::Result<&Game> {
        let query = query.to_lowercase();
        let mut titles = Vec::new();
        let mut aliases = Vec::new();
        for game in &self.games {
            match game.rank(&query) {
                Some(0) => titles.push(game),
                Some(1) => aliases.push(game),
                _ => {}
            }
        }
        let candidates = if titles.is_empty() { aliases } else { titles };
        match candidates.as_slice() {
            [game] => Ok(*game),
            [] => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No exact game title or alias matched. Use games search QUERY to find an ID.",
            )),
            _ => {
                let choices = candidates
                    .iter()
                    .map(|game| format!("{}\t{}", game.name, game.id))
                    .collect::<Vec<_>>()
                    .join("\n");
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Multiple applications match. Use games run ID with one of these IDs:\n{choices}"
                    ),
                ))
            }
        }
    }
}

impl Game {
    fn rank(&self, query: &str) -> Option<u8> {
        name_match(&self.name, query)
            .map(|rank| rank * 2)
            .into_iter()
            .chain(
                self.aliases
                    .iter()
                    .filter_map(|alias| name_match(alias, query).map(|rank| rank * 2 + 1)),
            )
            .min()
    }
}

fn name_match(name: &str, query: &str) -> Option<u8> {
    let name = name.to_lowercase();
    if name == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if name.contains(query) {
        Some(2)
    } else {
        None
    }
}

pub(super) fn command(args: &[String]) -> io::Result<()> {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if let [action, options @ ..] = args
        && action == "cycle"
    {
        let cycle = Cycle::parse(options)?;
        super::install_interrupt_handler()?;
        return cycle.run();
    }

    let (operation, input, json) = match args {
        [operation, input] => (operation.as_str(), input.trim(), false),
        [operation, input, flag] if flag == "--json" => (operation.as_str(), input.trim(), true),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };
    if input.is_empty() || input.starts_with("--") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
    }

    match operation {
        "search" => {
            let catalog = Catalog::load()?;
            let games = catalog.search(input);
            if json {
                return print_json(&games);
            }
            let mut stdout = io::stdout().lock();
            if games.is_empty() {
                writeln!(stdout, "No matching applications")?;
            }
            for game in games {
                writeln!(stdout, "{}\t{}", game.name, game.id)?;
            }
            Ok(())
        }
        "show" => {
            super::validate_application_id(input)?;
            let catalog = Catalog::load()?;
            let game = catalog
                .games
                .iter()
                .find(|game| game.id == input)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Application ID is not in the catalog",
                    )
                })?;
            if json {
                return print_json(game);
            }
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{}\t{}", game.name, game.id)?;
            if !game.aliases.is_empty() {
                writeln!(stdout, "Aliases: {}", game.aliases.join(", "))?;
            }
            Ok(())
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    }
}

struct Cycle {
    ids: Vec<String>,
    interval_seconds: u64,
    repeat: bool,
}

fn load_playlist_ids(path: &Path) -> io::Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Playlist {
        schema_version: u32,
        games: Vec<PlaylistEntry>,
    }

    #[derive(Deserialize)]
    struct PlaylistEntry {
        id: String,
    }

    let invalid_playlist = |message: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Playlist {}: {message}", path.display()),
        )
    };
    let contents = fs::read(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Cannot read playlist {}: {error}", path.display()),
        )
    })?;
    let playlist: Playlist =
        serde_json::from_slice(&contents).map_err(|error| invalid_playlist(&error.to_string()))?;
    if playlist.schema_version != 1 {
        return Err(invalid_playlist("expected schema_version 1"));
    }
    if playlist.games.len() < 2 {
        return Err(invalid_playlist("expected at least two entries in games"));
    }

    playlist
        .games
        .into_iter()
        .enumerate()
        .map(|(index, game)| {
            super::validate_application_id(&game.id)
                .map_err(|error| invalid_playlist(&format!("entry {}: {error}", index + 1)))?;
            Ok(game.id)
        })
        .collect()
}

impl Cycle {
    fn parse(args: &[String]) -> io::Result<Self> {
        let mut arguments = args.iter();
        let mut ids = Vec::new();
        let mut file = None;
        let mut interval = None;
        let mut repeat = false;
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--file" => {
                    if file.is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--file can be specified only once",
                        ));
                    }
                    file = Some(
                        arguments
                            .next()
                            .filter(|path| !path.is_empty() && !path.starts_with("--"))
                            .ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidInput, "--file expects a path")
                            })?,
                    );
                }
                "--interval" if interval.is_none() => {
                    interval = Some(
                        arguments
                            .next()
                            .and_then(|value| value.parse::<NonZeroU64>().ok())
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    "--interval expects a positive number of seconds",
                                )
                            })?
                            .get(),
                    );
                }
                "--repeat" if !repeat => repeat = true,
                option if option.starts_with('-') => {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
                }
                id => {
                    super::validate_application_id(id)?;
                    ids.push(id.to_owned());
                }
            }
        }
        let interval_seconds = interval.unwrap_or(DEFAULT_CYCLE_INTERVAL);
        super::runtime_deadline(Instant::now(), interval_seconds)?;
        if let Some(file) = file {
            if !ids.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--file cannot be combined with positional Application IDs",
                ));
            }
            ids = load_playlist_ids(Path::new(file))?;
        } else if ids.len() < 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "games cycle requires at least two Application IDs",
            ));
        }
        Ok(Self {
            ids,
            interval_seconds,
            repeat,
        })
    }

    fn run(&self) -> io::Result<()> {
        let paths = SocketPaths::from_environment()?;
        let mut active = None;
        let result = self.play(&paths, &mut active);
        let cleanup = active.map_or(Ok(()), |(connection, nonce)| {
            let clear = super::clear_activity(&connection.writer, &connection.rx, &nonce);
            let close = connection.close();
            clear.and(close)
        });
        match result {
            Ok(()) => cleanup,
            Err(error) if error.kind() == io::ErrorKind::Interrupted && cycle_interrupted() => {
                cleanup
            }
            Err(error) => {
                if let Err(cleanup_error) = cleanup {
                    eprintln!("[RPC] {cleanup_error}");
                }
                Err(error)
            }
        }
    }

    fn play(
        &self,
        paths: &SocketPaths,
        active: &mut Option<(DiscordConnection, String)>,
    ) -> io::Result<()> {
        loop {
            for id in &self.ids {
                if cycle_interrupted() {
                    return Ok(());
                }
                self.play_entry(paths, id, active).map_err(|error| {
                    let message = super::describe_runtime_error(&error);
                    io::Error::new(
                        error.kind(),
                        format!("Cycle stopped at application {id}: {message}"),
                    )
                })?;
            }
            if !self.repeat {
                return Ok(());
            }
        }
    }

    fn play_entry(
        &self,
        paths: &SocketPaths,
        id: &str,
        active: &mut Option<(DiscordConnection, String)>,
    ) -> io::Result<()> {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let mut end = None;
        let mut attempt = 0;
        loop {
            match publish_cycle_entry(paths, id, started, end, active).and_then(|()| {
                let connection = &active.as_ref().expect("publication succeeded").0;
                let deadline = match end {
                    Some(deadline) => deadline,
                    None => super::runtime_deadline(Instant::now(), self.interval_seconds)?,
                };
                end = Some(deadline);
                super::wait_until(&connection.rx, end, cycle_interrupted)
            }) {
                Err(error)
                    if super::is_retryable_error(error.kind())
                        && attempt < super::MAX_RECONNECT_ATTEMPTS
                        && !super::session_expired(end) =>
                {
                    let delay = super::retry_delay(attempt);
                    let delay = end.map_or(delay, |deadline| {
                        delay.min(deadline.saturating_duration_since(Instant::now()))
                    });
                    attempt += 1;
                    eprintln!("[RPC] Cycle reconnect attempt {attempt}: {error}");
                    if !super::wait_retry_delay(delay) {
                        return Ok(());
                    }
                }
                result => return result,
            }
        }
    }
}

fn cycle_interrupted() -> bool {
    super::INTERRUPTED.load(Ordering::SeqCst)
}

fn publish_cycle_entry(
    paths: &SocketPaths,
    id: &str,
    started: u64,
    deadline: Option<Instant>,
    active: &mut Option<(DiscordConnection, String)>,
) -> io::Result<()> {
    let next = super::find_discord_connection(paths, id, deadline, false)?;
    if cycle_interrupted() {
        return next.close().and(Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Cycle stopped before publication",
        )));
    }
    let session = super::SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let nonce = format!("drc-{}-{started}-{session}", std::process::id());
    println!("[RPC] Application ID: {id}");

    let result = super::send_activity_and_wait(
        &next.writer,
        &next.rx,
        &nonce,
        Some(super::build_activity_payload(started, &Default::default())),
        deadline,
        true,
    );
    if let Err(error) = result {
        // An unacknowledged request may still have replaced the previous activity.
        // Keep its connection for shutdown, except on an explicit RPC rejection.
        if error
            .get_ref()
            .is_some_and(|source| source.is::<super::RpcRejection>())
        {
            let _ = next.close();
            return Err(error);
        }
        if let Some((previous, _)) = active.replace((next, format!("{nonce}-clear"))) {
            let _ = previous.close();
        }
        return Err(error);
    }

    println!("[RPC] Activity acknowledged");
    if let Some((previous, _)) = active.replace((next, format!("{nonce}-clear"))) {
        // Clearing the old presence would send null for the same PID as the new one.
        previous.close()?;
    }
    Ok(())
}

pub(super) fn run_options(args: &[String]) -> io::Result<CliOptions> {
    let [target, timing @ ..] = args else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
    };
    let target = target.trim();
    if target.is_empty()
        || target.starts_with('-')
        || timing.len() > 1
        || timing.first().is_some_and(|value| {
            value != "--forever" && !value.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
    }

    let app_id = if target.bytes().all(|byte| byte.is_ascii_digit()) {
        target.to_owned()
    } else {
        Catalog::load()?.resolve_exact(target)?.id.clone()
    };
    let mut foreground = vec!["discord-rpc-cli".into(), app_id];
    foreground.extend_from_slice(timing);
    super::parse_cli_args(&foreground)
}

fn print_json(value: &impl Serialize) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value).map_err(io::Error::other)?;
    writeln!(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_parses_five_ids_in_order_with_a_ten_second_default() {
        let ids = ["1", "2", "3", "4", "5"].map(str::to_owned);
        let cycle = Cycle::parse(&ids).unwrap();
        assert_eq!(cycle.ids, ids);
        assert_eq!(cycle.interval_seconds, 10);
        assert!(!cycle.repeat);

        let options = ["--interval", "3", "--repeat", "2", "1"].map(str::to_owned);
        let cycle = Cycle::parse(&options).unwrap();
        assert_eq!(cycle.ids, ["2", "1"]);
        assert_eq!(cycle.interval_seconds, 3);
        assert!(cycle.repeat);
    }

    #[test]
    fn cycle_validates_the_entire_list_before_connecting() {
        for options in [
            ["--interval", "0", "1", "2"].as_slice(),
            ["--interval", "18446744073709551615", "1", "2"].as_slice(),
            ["1", "2", "invalid"].as_slice(),
            ["1"].as_slice(),
            ["--file", "--repeat"].as_slice(),
            ["--file", "missing.json", "1", "2"].as_slice(),
            ["--file", "a.json", "--file", "b.json"].as_slice(),
        ] {
            let args = options
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>();
            assert!(Cycle::parse(&args).is_err());
        }
    }

    #[test]
    fn cycle_can_load_ids_from_an_existing_catalog_in_order() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/discord-games.json");
        let args = vec![
            "--file".to_owned(),
            path.to_string_lossy().into_owned(),
            "--interval".to_owned(),
            "3".to_owned(),
            "--repeat".to_owned(),
        ];
        let cycle = Cycle::parse(&args).unwrap();
        let expected: Vec<_> = Catalog::load()
            .unwrap()
            .games
            .into_iter()
            .map(|game| game.id)
            .collect();
        assert_eq!(cycle.ids, expected);
        assert_eq!(cycle.interval_seconds, 3);
        assert!(cycle.repeat);
    }

    #[test]
    fn bundled_search_preserves_duplicates_and_prioritizes_exact_names() {
        let catalog = Catalog::load().unwrap();
        let matches = catalog.search("  Resident Evil 2  ".trim());
        let exact: Vec<_> = matches
            .iter()
            .take_while(|game| game.name.eq_ignore_ascii_case("Resident Evil 2"))
            .map(|game| &game.id)
            .collect();
        assert!(exact.len() > 1);
        assert!(exact.windows(2).all(|pair| pair[0] != pair[1]));
    }

    #[test]
    fn bundled_search_matches_alias_and_preserves_id_as_text() {
        let catalog = Catalog::load().unwrap();
        let game = catalog.search("MINECRAFT LAUNCHER")[0];
        assert_eq!(game.id, "1402418491272986635");
        assert_eq!(game.name, "Minecraft");
        assert_eq!(
            serde_json::to_value(game).unwrap()["id"].as_str(),
            Some(game.id.as_str())
        );
    }

    #[test]
    fn game_run_resolves_exact_titles_and_aliases_without_description() {
        let options = run_options(&["  GRAND THEFT AUTO VI  ".into(), "300".into()]).unwrap();
        assert_eq!(options.app_id, "1445160676522856458");
        assert_eq!(options.duration_seconds, 300);
        assert_eq!(options.activity, crate::ActivityConfig::default());

        let options = run_options(&["Minecraft Launcher".into(), "--forever".into()]).unwrap();
        assert_eq!(options.app_id, "1402418491272986635");
        assert!(options.persistent);

        let options = run_options(&["945719893381222540".into()]).unwrap();
        assert_eq!(options.app_id, "945719893381222540");
        assert_eq!(options.duration_seconds, crate::DEFAULT_DURATION_SECONDS);
    }

    #[test]
    fn game_run_rejects_ambiguous_and_partial_titles() {
        let error = run_options(&["Resident Evil 2".into()]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        for id in [
            "1124358738774601899",
            "1129504165727584307",
            "1562677993157959791",
        ] {
            assert!(error.to_string().contains(id));
        }
        let error = run_options(&["Grand Theft Aut".into()]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
