use super::{
    ActivityConfig, ActivityField, CliOptions, DEFAULT_DURATION_SECONDS, validate_application_id,
};
use crate::activity_payload::preview_activity_payload;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const SCHEMA_VERSION: u32 = 1;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalConfig {
    schema_version: u32,
    default_profile: Option<String>,
    #[serde(default)]
    defaults: Defaults,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    duration_seconds: Option<NonZeroU64>,
    #[serde(default)]
    activity: ActivityConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    schema_version: u32,
    application_id: String,
    duration_seconds: Option<NonZeroU64>,
    #[serde(default)]
    unset: Vec<ActivityField>,
    #[serde(default)]
    activity: ActivityConfig,
}

impl Profile {
    fn merge_activity(&self, mut defaults: ActivityConfig) -> ActivityConfig {
        for &field in &self.unset {
            field.clear(&mut defaults);
        }
        defaults.overlay(self.activity.clone())
    }
}

pub(super) fn load_cli_options(args: &[String]) -> io::Result<CliOptions> {
    let (name, overrides) = match args.split_first() {
        Some((name, rest)) if !name.starts_with("--") => (Some(name.as_str()), rest),
        _ => (None, args),
    };
    load_profile_with_overrides(&config_directory()?, name, overrides)
}

pub(super) fn load_named_profile(name: &str) -> io::Result<CliOptions> {
    load_profile_with_overrides(&config_directory()?, Some(name), &[])
}

fn config_directory() -> io::Result<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .map(|path| path.join("discord-rpc-cli"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Cannot locate config directory: set XDG_CONFIG_HOME or HOME",
            )
        })
}

fn read_global(directory: &Path) -> io::Result<GlobalConfig> {
    Ok(read_global_file(&directory.join("config.toml"))?.unwrap_or_default())
}

fn read_global_file(path: &Path) -> io::Result<Option<GlobalConfig>> {
    let Some(config) = read_document::<GlobalConfig>(path)? else {
        return Ok(None);
    };
    check_version(path, config.schema_version)?;
    if let Some(name) = &config.default_profile {
        validate_profile_name(name).map_err(|error| invalid_file(path, error))?;
    }
    Ok(Some(config))
}

fn load_profile_with_overrides(
    directory: &Path,
    requested: Option<&str>,
    overrides: &[String],
) -> io::Result<CliOptions> {
    let global = read_global(directory)?;
    let name = requested
        .or(global.default_profile.as_deref())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "No default profile configured; pass --profile NAME",
            )
        })?;
    let path = profile_path(directory, name)?;
    let profile = read_profile(&path)?;
    let activity = profile.merge_activity(global.defaults.activity);
    let duration_seconds = profile
        .duration_seconds
        .or(global.defaults.duration_seconds)
        .map_or(DEFAULT_DURATION_SECONDS, NonZeroU64::get);

    if overrides.is_empty() {
        activity
            .validate()
            .map_err(|error| invalid_file(&path, error))?;
        return Ok(CliOptions {
            app_id: profile.application_id,
            duration_seconds,
            activity,
            persistent: false,
            update: None,
        });
    }

    let mut args = vec!["discord-rpc-cli".into(), profile.application_id];
    if overrides.first().is_some_and(|arg| arg.starts_with("--")) {
        args.push(duration_seconds.to_string());
    }
    args.extend_from_slice(overrides);
    super::parse_cli_with_activity(&args, activity)
}

pub(super) fn profile_command(args: &[String]) -> io::Result<Option<CliOptions>> {
    let directory = config_directory()?;
    match args {
        [action] if action == "list" => {
            for name in list_profiles(&directory)? {
                println!("{name}");
            }
        }
        [action, name, overrides @ ..] if action == "run" => {
            return load_profile_with_overrides(&directory, Some(name), overrides).map(Some);
        }
        [action, name, overrides @ ..] if action == "validate" || action == "preview" => {
            let options = load_profile_with_overrides(&directory, Some(name), overrides)?;
            options.session_schedule(Instant::now())?;
            if action == "validate" {
                println!("Profile {name} is valid");
            } else {
                let mut stdout = io::stdout().lock();
                serde_json::to_writer_pretty(&mut stdout, &profile_preview(name, &options))
                    .map_err(io::Error::other)?;
                writeln!(stdout)?;
            }
        }
        [action, name] if action == "show" => {
            let path = profile_path(&directory, name)?;
            let source = fs::read_to_string(&path)?;
            io::stdout().write_all(redact_profile(&path, source)?.as_bytes())?;
        }
        [action, name, flag] if action == "show" && flag == "--show-secrets" => {
            let path = profile_path(&directory, name)?;
            io::stdout().write_all(&fs::read(path)?)?;
        }
        [action, name, application_id] if action == "create" => {
            create_profile(&directory, name, application_id)?;
            println!("Created profile {name}");
        }
        [action, source, target] if action == "clone" => {
            clone_profile(&directory, source, target)?;
            println!("Cloned profile {source} as {target}");
        }
        [action] if action == "default" => {
            if let Some(name) = read_global(&directory)?.default_profile {
                println!("{name}");
            }
        }
        [action, flag] if action == "default" && flag == "--clear" => {
            set_default_profile(&directory, None)?;
            println!("Default profile cleared");
        }
        [action, name] if action == "default" => {
            set_default_profile(&directory, Some(name))?;
            println!("Default profile: {name}");
        }
        [action, name] if action == "edit" => {
            let path = profile_path(&directory, name)?;
            let editor = env::var_os("VISUAL")
                .filter(|value| !value.is_empty())
                .or_else(|| env::var_os("EDITOR").filter(|value| !value.is_empty()))
                .unwrap_or_else(|| "vi".into());
            edit_profile(&path, &editor, read_global(&directory)?.defaults.activity)?;
        }
        [action, name] if action == "migrate" => {
            let path = profile_path(&directory, name)?;
            print_migration(&path, migrate_profile(&directory, &path)?);
        }
        [action, name] if action == "delete" => {
            delete_named_profile(&directory, name)?;
            println!("Deleted profile {name}");
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Usage: discord-rpc-cli profile list | show NAME [--show-secrets] | create NAME APP_ID | clone SOURCE TARGET | default [NAME|--clear] | edit NAME | delete NAME | migrate NAME | run NAME | validate NAME | preview NAME",
            ));
        }
    }
    Ok(None)
}

fn profile_preview(name: &str, options: &CliOptions) -> Value {
    let update = options.update.as_ref().map(|update| {
        json!({
            "after_seconds": update.after_seconds,
            "timer": update.activity.timer,
            "activity": preview_activity_payload(&update.activity),
        })
    });
    json!({
        "profile": name,
        "application_id": options.app_id,
        "persistent": options.persistent,
        "duration_seconds": (!options.persistent).then_some(options.duration_seconds),
        "timer": options.activity.timer,
        "activity": preview_activity_payload(&options.activity),
        "update": update,
    })
}

pub(super) fn config_command(args: &[String]) -> io::Result<()> {
    if !matches!(args, [command] if command == "migrate") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: discord-rpc-cli config migrate",
        ));
    }
    let path = config_directory()?.join("config.toml");
    let backup = migrate_file(&path, |candidate| read_global_file(candidate).map(|_| ()))?;
    print_migration(&path, backup);
    Ok(())
}

fn migrate_profile(directory: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let defaults = read_global(directory)?.defaults.activity;
    migrate_file(path, |candidate| {
        read_profile(candidate)?
            .merge_activity(defaults)
            .validate()
            .map_err(|error| invalid_file(path, error))
    })
}

fn print_migration(path: &Path, backup: Option<PathBuf>) {
    if let Some(backup) = backup {
        println!("Migrated {} to schema {SCHEMA_VERSION}", path.display());
        println!("Backup: {}", backup.display());
    } else {
        println!("Already on schema {SCHEMA_VERSION}: {}", path.display());
    }
}

fn migrate_file(
    path: &Path,
    validate: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<Option<PathBuf>> {
    let directory = path
        .parent()
        .expect("configuration file has a parent directory");
    let lock = fs::File::open(directory)?;
    lock.lock()?;
    let target = fs::canonicalize(path)?;
    let parent = target
        .parent()
        .expect("configuration file has a parent directory");
    let original = fs::read_to_string(&target)?;
    let document: toml::Table = parse_document(path, &original)?;

    if let Some(version) = document.get("schema_version") {
        if version.as_integer() != Some(i64::from(SCHEMA_VERSION)) {
            return Err(invalid_file(
                path,
                format!("Unsupported schema_version; expected {SCHEMA_VERSION}"),
            ));
        }
        validate(&target).map_err(|error| invalid_file(path, error))?;
        return Ok(None);
    }

    let migrated = format!("schema_version = {SCHEMA_VERSION}\n{original}");
    let draft = ProfileDraft::new(parent, migrated.as_bytes())?;
    validate(&draft.0).map_err(|error| invalid_file(path, error))?;

    let mut backup_path = target.as_os_str().to_os_string();
    backup_path.push(".bak");
    let backup_path = PathBuf::from(backup_path);
    let backup = ProfileDraft::new(parent, original.as_bytes())?;
    fs::hard_link(&backup.0, &backup_path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Cannot create backup {}: {error}", backup_path.display()),
        )
    })?;
    fs::rename(&draft.0, &target)?;
    Ok(Some(backup_path))
}

fn profile_path(directory: &Path, name: &str) -> io::Result<PathBuf> {
    validate_profile_name(name)?;
    Ok(directory.join("profiles").join(format!("{name}.toml")))
}

fn read_profile(path: &Path) -> io::Result<Profile> {
    let profile: Profile = read_document(path)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("Profile file not found: {}", path.display()),
        )
    })?;
    validate_profile_document(path, &profile)?;
    Ok(profile)
}

fn validate_profile_document(path: &Path, profile: &Profile) -> io::Result<()> {
    check_version(path, profile.schema_version)?;
    validate_application_id(&profile.application_id).map_err(|error| invalid_file(path, error))
}

pub(super) fn profile_names() -> io::Result<Vec<String>> {
    list_profiles(&config_directory()?)
}

fn list_profiles(directory: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(directory.join("profiles")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension() == Some(OsStr::new("toml"))
            && path.is_file()
            && let Some(name) = path.file_stem().and_then(OsStr::to_str)
            && validate_profile_name(name).is_ok()
        {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn create_profile(directory: &Path, name: &str, application_id: &str) -> io::Result<()> {
    let path = profile_path(directory, name)?;
    validate_application_id(application_id)?;
    let parent = directory.join("profiles");
    fs::create_dir_all(&parent)?;
    let contents =
        format!("schema_version = {SCHEMA_VERSION}\napplication_id = \"{application_id}\"\n");
    let draft = ProfileDraft::new(&parent, contents.as_bytes())?;
    fs::hard_link(&draft.0, path)
}

fn clone_profile(directory: &Path, source: &str, target: &str) -> io::Result<()> {
    let source = profile_path(directory, source)?;
    let target = profile_path(directory, target)?;
    let profiles = directory.join("profiles");
    let lock = fs::File::open(&profiles)?;
    lock.lock()?;
    let original = fs::read_to_string(&source)?;
    let profile: Profile = parse_document(&source, &original)?;
    validate_profile_document(&source, &profile)?;
    profile
        .merge_activity(read_global(directory)?.defaults.activity)
        .validate()
        .map_err(|error| invalid_file(&source, error))?;
    let draft = ProfileDraft::new(&profiles, original.as_bytes())?;
    fs::hard_link(&draft.0, target)
}

fn set_default_profile(directory: &Path, name: Option<&str>) -> io::Result<()> {
    if let Some(name) = name {
        validate_profile_name(name)?;
    } else if !directory.exists() {
        return Ok(());
    }
    let lock = fs::File::open(directory)?;
    lock.lock()?;
    let path = directory.join("config.toml");
    let current = read_global_file(&path)?;
    if let Some(name) = name {
        load_profile_with_overrides(directory, Some(name), &[])?;
    } else if current
        .as_ref()
        .and_then(|config| config.default_profile.as_ref())
        .is_none()
    {
        return Ok(());
    }

    let (target, original) = match fs::symlink_metadata(&path) {
        Ok(_) => {
            let target = fs::canonicalize(&path)?;
            let original = fs::read_to_string(&target)?;
            (target, Some(original))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (path.clone(), None),
        Err(error) => return Err(error),
    };
    let blank = format!("schema_version = {SCHEMA_VERSION}\n");
    let mut document = original
        .as_deref()
        .unwrap_or(&blank)
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| invalid_file(&target, "Invalid TOML syntax"))?;
    if let Some(name) = name {
        if let Some(value) = document
            .get_mut("default_profile")
            .and_then(toml_edit::Item::as_value_mut)
        {
            let decor = value.decor().clone();
            *value = toml_edit::Value::from(name);
            *value.decor_mut() = decor;
        } else {
            document["default_profile"] = toml_edit::value(name);
        }
    } else {
        document.remove("default_profile");
    }
    let rendered = document.to_string();
    let draft = ProfileDraft::new(
        target.parent().expect("config has a parent"),
        rendered.as_bytes(),
    )?;
    if let Some(original) = original {
        if fs::canonicalize(&path)? != target || fs::read_to_string(&target)? != original {
            return Err(io::Error::other(
                "Global configuration changed during the update",
            ));
        }
        fs::rename(&draft.0, &target)
    } else {
        fs::hard_link(&draft.0, &target)
    }
}

fn delete_named_profile(directory: &Path, name: &str) -> io::Result<()> {
    let path = profile_path(directory, name)?;
    let lock = fs::File::open(directory)?;
    lock.lock()?;
    if read_global(directory)?.default_profile.as_deref() == Some(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose another default profile or run profile default --clear before deleting it",
        ));
    }
    delete_profile(&path)
}

fn delete_profile(path: &Path) -> io::Result<()> {
    let lock = fs::File::open(path.parent().expect("profile has a parent directory"))?;
    lock.lock()?;
    fs::remove_file(path)
}

fn edit_profile(path: &Path, editor: &OsStr, defaults: ActivityConfig) -> io::Result<()> {
    let target = fs::canonicalize(path)?;
    let original = fs::read(&target)?;
    let parent = target.parent().expect("profile has a parent directory");
    let draft = ProfileDraft::new(parent, &original)?;
    let status = Command::new(editor).arg(&draft.0).status()?;
    if !status.success() {
        return Err(io::Error::other(format!("Editor exited with {status}")));
    }
    read_profile(&draft.0)?
        .merge_activity(defaults)
        .validate()
        .map_err(|error| invalid_file(path, error))?;

    let lock = fs::File::open(path.parent().expect("profile has a parent directory"))?;
    lock.lock()?;
    if fs::canonicalize(path)? != target || fs::read(&target)? != original {
        return Err(io::Error::other(
            "Profile changed while the editor was open",
        ));
    }
    fs::rename(&draft.0, target)
}

struct ProfileDraft(PathBuf);

impl ProfileDraft {
    fn new(parent: &Path, bytes: &[u8]) -> io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        let path = parent.join(format!(
            ".draft-{}-{}.toml",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed),
        ));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let draft = Self(path);
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(draft)
    }
}

impl Drop for ProfileDraft {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn read_document<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read_to_string(path) {
        Ok(source) => parse_document(path, &source).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

fn parse_document<T: DeserializeOwned>(path: &Path, source: &str) -> io::Result<T> {
    toml::from_str(source).map_err(|error| {
        // Parser output can include the original input line or an invalid value.
        let message = if let Some(span) = error.span() {
            let line = source
                .bytes()
                .take(span.start)
                .filter(|&byte| byte == b'\n')
                .count()
                + 1;
            format!("Invalid TOML syntax or value at line {line}")
        } else {
            "Invalid TOML syntax or value".into()
        };
        invalid_file(path, message)
    })
}

fn redact_profile(path: &Path, source: String) -> io::Result<String> {
    let mut document: toml::Table = parse_document(path, &source)?;
    if let Some(activity) = document
        .get_mut("activity")
        .and_then(toml::Value::as_table_mut)
        && activity.remove("secrets").is_some()
    {
        return toml::to_string_pretty(&document)
            .map_err(|_| invalid_file(path, "Could not render the redacted profile"));
    }
    Ok(source)
}

fn check_version(path: &Path, version: u32) -> io::Result<()> {
    if version != SCHEMA_VERSION {
        return Err(invalid_file(
            path,
            format!("Unsupported schema_version {version}; expected {SCHEMA_VERSION}"),
        ));
    }
    Ok(())
}

fn invalid_file(path: &Path, error: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {error}", path.display()),
    )
}

pub(super) fn validate_profile_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Profile name must contain 1-64 ASCII letters, digits, hyphens or underscores",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_preview_removes_activity_secrets() {
        let path = Path::new("work.toml");
        let source = concat!(
            "schema_version = 1\napplication_id = '123'\n",
            "[activity]\ndetails = 'Playing'\n",
            "[activity.secrets]\njoin = 'join-key'\nspectate = 'spectate-key'\nmatch = 'match-key'\n"
        );
        let preview = redact_profile(path, source.to_owned()).unwrap();
        let document: toml::Table = toml::from_str(&preview).unwrap();
        assert_eq!(document["activity"]["details"].as_str(), Some("Playing"));
        assert!(document["activity"].get("secrets").is_none());
        assert!(!preview.contains("-key"));
    }

    #[test]
    fn invalid_toml_diagnostic_keeps_location_without_source() {
        let source = "[activity.secrets]\njoin = 'secret-value' junk\n";
        let error = parse_document::<toml::Table>(Path::new("work.toml"), source).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("work.toml"));
        assert!(message.contains("line 2"));
        assert!(!message.contains("secret-value"));
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    fn load_profile(directory: &Path, name: Option<&str>) -> io::Result<CliOptions> {
        load_profile_with_overrides(directory, name, &[])
    }

    const PROFILE: &str = r#"
schema_version = 1
application_id = "123456789012345678"
"#;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let dir = env::temp_dir().join(format!(
                "drc-config-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).unwrap();
            fs::create_dir(dir.join("profiles")).unwrap();
            Self(dir)
        }

        fn write(&self, path: &str, content: &str) {
            fs::write(self.0.join(path), content).unwrap();
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn preview_shows_resolved_activity_and_redacts_scheduled_replacement() {
        let dir = Directory::new();
        dir.write(
            "config.toml",
            "schema_version = 1\n[defaults.activity]\ndetails = 'Default details'\nstate = 'Default state'\n",
        );
        dir.write(
            "profiles/work.toml",
            &format!("{PROFILE}\n[activity]\ndetails = 'Profile details'\n[activity.secrets]\nspectate = 'profile-key'\n"),
        );
        let overrides = [
            "90",
            "--state",
            "CLI state",
            "--update-after",
            "15",
            "--details",
            "Replacement",
            "--start",
            "42",
            "--spectate-secret",
            "replacement-key",
        ]
        .map(str::to_owned);
        let options = load_profile_with_overrides(&dir.0, Some("work"), &overrides).unwrap();

        assert_eq!(
            profile_preview("work", &options),
            json!({
                "profile": "work",
                "application_id": "123456789012345678",
                "persistent": false,
                "duration_seconds": 90,
                "timer": null,
                "activity": {
                    "details": "Profile details",
                    "state": "CLI state",
                    "timestamps": {"start": null},
                },
                "update": {
                    "after_seconds": 15,
                    "timer": null,
                    "activity": {"details": "Replacement", "timestamps": {"start": 42}},
                },
            }),
        );
    }

    #[test]
    fn clone_and_default_keep_existing_files_and_resolve_unset_fields() {
        let dir = Directory::new();
        let original = format!(
            "{PROFILE}\nunset = ['state', 'large_image']\n[activity]\nstate = 'Local'\n[activity.timer]\nmode = 'countdown'\nseconds = 30\n"
        );
        dir.write("profiles/source.toml", &original);
        dir.write(
            "config.toml",
            "schema_version = 1\n# keep this comment\n[defaults.activity]\nstate = 'Global'\nlarge_image = 'banner'\n",
        );
        clone_profile(&dir.0, "source", "copy").unwrap();
        assert!(clone_profile(&dir.0, "source", "copy").is_err());
        assert_eq!(
            fs::read_to_string(dir.0.join("profiles/copy.toml")).unwrap(),
            original
        );
        set_default_profile(&dir.0, Some("copy")).unwrap();
        assert!(set_default_profile(&dir.0, Some("missing")).is_err());
        let settings = fs::read_to_string(dir.0.join("config.toml")).unwrap();
        assert!(settings.contains("# keep this comment"));
        assert!(settings.contains("large_image = 'banner'"));
        let options = load_profile(&dir.0, None).unwrap();
        assert_eq!(options.activity.state.as_deref(), Some("Local"));
        assert!(options.activity.large_image.is_none());
        assert_eq!(
            super::super::build_activity_payload(100, &options.activity),
            json!({"state": "Local", "timestamps": {"end": 130}})
        );
        assert_eq!(
            profile_preview("copy", &options)["timer"],
            json!({"mode": "countdown", "seconds": 30})
        );
        assert!(delete_named_profile(&dir.0, "copy").is_err());
        set_default_profile(&dir.0, None).unwrap();
        delete_named_profile(&dir.0, "copy").unwrap();
    }

    #[test]
    fn migrates_config_and_preserves_original_as_backup() {
        let dir = Directory::new();
        let path = dir.0.join("config.toml");
        let original = "# Keep this comment\r\n[defaults]\r\nduration_seconds = 180\r\n";
        dir.write("config.toml", original);

        let backup = migrate_file(&path, |candidate| read_global_file(candidate).map(|_| ()))
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        let migrated = fs::read_to_string(&path).unwrap();
        assert_eq!(migrated, format!("schema_version = 1\n{original}"));
        assert_eq!(
            read_global(&dir.0)
                .unwrap()
                .defaults
                .duration_seconds
                .map(NonZeroU64::get),
            Some(180)
        );

        assert!(
            migrate_file(&path, |candidate| read_global_file(candidate).map(|_| ()))
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), migrated);
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    }

    #[test]
    fn migrates_profile_using_global_activity_defaults() {
        let dir = Directory::new();
        dir.write(
            "config.toml",
            "schema_version = 1\n[defaults.activity]\ninstance = true",
        );
        let original = "application_id = '123'\n[activity.secrets]\nmatch = 'demo'\n";
        dir.write("profiles/work.toml", original);

        let backup = migrate_profile(&dir.0, &profile_path(&dir.0, "work").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), original);
        let options = load_profile(&dir.0, Some("work")).unwrap();
        assert_eq!(options.app_id, "123");
        assert_eq!(options.activity.secrets.match_id.as_deref(), Some("demo"));
    }

    #[test]
    fn rejects_unknown_fields_and_versions_without_touching_files() {
        let dir = Directory::new();
        let path = profile_path(&dir.0, "work").unwrap();
        for original in [
            "application_id = '123'\nunknown = true\n",
            "schema_version = 99\napplication_id = '123'\n",
            "application_id = [",
        ] {
            dir.write("profiles/work.toml", original);
            assert_eq!(
                migrate_profile(&dir.0, &path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            assert!(!dir.0.join("profiles/work.toml.bak").exists());
        }
    }

    #[test]
    fn preserves_existing_backup_and_leaves_source_unchanged() {
        let dir = Directory::new();
        let path = profile_path(&dir.0, "work").unwrap();
        let original = "application_id = '123'\n";
        dir.write("profiles/work.toml", original);
        dir.write("profiles/work.toml.bak", "existing backup");
        assert_eq!(
            migrate_profile(&dir.0, &path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            fs::read_to_string(dir.0.join("profiles/work.toml.bak")).unwrap(),
            "existing backup"
        );
    }

    #[test]
    fn creates_lists_and_deletes_profiles_without_overwriting() {
        let dir = Directory::new();
        assert!(list_profiles(&dir.0).unwrap().is_empty());
        create_profile(&dir.0, "work", "123").unwrap();
        create_profile(&dir.0, "games", "456").unwrap();
        assert_eq!(list_profiles(&dir.0).unwrap(), ["games", "work"]);
        assert_eq!(
            create_profile(&dir.0, "work", "789").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(load_profile(&dir.0, Some("work")).unwrap().app_id, "123");
        delete_profile(&profile_path(&dir.0, "work").unwrap()).unwrap();
        assert_eq!(list_profiles(&dir.0).unwrap(), ["games"]);
    }

    #[test]
    fn editor_only_replaces_profile_with_valid_toml() {
        use std::os::unix::fs::PermissionsExt;

        let dir = Directory::new();
        let profile = profile_path(&dir.0, "work").unwrap();
        dir.write("profiles/work.toml", PROFILE);
        let editor = dir.0.join("editor");
        dir.write("editor", "#!/bin/sh\nprintf 'broken = [\\n' > \"$1\"\n");
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            edit_profile(&profile, editor.as_os_str(), ActivityConfig::default())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read_to_string(&profile).unwrap(), PROFILE);

        dir.write(
            "editor",
            "#!/bin/sh\nprintf 'duration_seconds = 42\\n' >> \"$1\"\n",
        );
        edit_profile(&profile, editor.as_os_str(), ActivityConfig::default()).unwrap();
        assert_eq!(
            load_profile(&dir.0, Some("work")).unwrap().duration_seconds,
            42
        );
    }

    #[test]
    fn resolves_global_profile_and_cli_overrides() {
        let dir = Directory::new();
        dir.write(
            "config.toml",
            r#"
schema_version = 1
[defaults]
duration_seconds = 180
[defaults.activity]
details = "Global"
state = "Lobby"
[defaults.activity.party]
id = "room-42"
[[defaults.activity.buttons]]
label = "Global"
url = "https://example.com"
"#,
        );
        dir.write(
            "profiles/work.toml",
            &format!(
                "{PROFILE}{}",
                r#"
duration_seconds = 90
[activity]
details = "Profile"
[activity.party]
size = [2, 5]
"#
            ),
        );
        let inherited = load_profile(&dir.0, Some("work")).unwrap();
        assert_eq!(inherited.activity.details.as_deref(), Some("Profile"));
        assert_eq!(inherited.activity.state.as_deref(), Some("Lobby"));
        assert_eq!(inherited.activity.buttons()[0].label, "Global");
        let args = [
            "30",
            "--details",
            "CLI",
            "--button",
            "CLI",
            "https://example.com/docs",
            "--join-secret",
            "demo",
            "--update-after",
            "5",
            "--state",
            "Round 1",
        ]
        .map(str::to_owned);
        let options = load_profile_with_overrides(&dir.0, Some("work"), &args).unwrap();
        assert_eq!(options.duration_seconds, 30);
        assert_eq!(options.activity.details.as_deref(), Some("CLI"));
        assert_eq!(options.activity.state.as_deref(), Some("Lobby"));
        assert_eq!(options.activity.party.size, Some([2, 5]));
        assert_eq!(options.activity.buttons().len(), 1);
        assert_eq!(options.activity.buttons()[0].label, "CLI");
        let update = options.update.unwrap();
        assert_eq!(update.activity.state.as_deref(), Some("Round 1"));
        assert!(update.activity.details.is_none());
    }

    #[test]
    fn explicit_empty_buttons_clear_the_inherited_list() {
        let dir = Directory::new();
        dir.write(
            "config.toml",
            r#"
schema_version = 1
[[defaults.activity.buttons]]
label = "Global"
url = "https://example.com"
"#,
        );
        dir.write(
            "profiles/work.toml",
            &format!("{PROFILE}\n[activity]\nbuttons = []"),
        );
        let options = load_profile(&dir.0, Some("work")).unwrap();
        assert!(options.activity.buttons().is_empty());
    }

    #[test]
    fn loads_named_profile_without_global_config() {
        let dir = Directory::new();
        dir.write("profiles/work.toml", PROFILE);
        let options = load_profile(&dir.0, Some("work")).unwrap();
        assert_eq!(options.app_id, "123456789012345678");
        assert_eq!(options.duration_seconds, DEFAULT_DURATION_SECONDS);
        assert!(options.update.is_none());
    }

    #[test]
    fn selects_global_default_and_applies_duration() {
        let dir = Directory::new();
        dir.write(
            "config.toml",
            "schema_version = 1\ndefault_profile = 'work'\n[defaults]\nduration_seconds = 180",
        );
        dir.write("profiles/work.toml", PROFILE);
        dir.write(
            "profiles/play.toml",
            &format!("{PROFILE}duration_seconds = 90"),
        );
        assert_eq!(load_profile(&dir.0, None).unwrap().duration_seconds, 180);
        assert_eq!(
            load_profile(&dir.0, Some("play")).unwrap().duration_seconds,
            90
        );
    }

    #[test]
    fn loads_nested_activity_from_toml() {
        let dir = Directory::new();
        let activity = r#"
[activity]
details = "Editing"
large_image = "editor"
instance = true
[activity.timestamps]
start = 100
end = 200
[activity.party]
id = "room-42"
size = [2, 5]
[activity.secrets]
join = "join-demo"
match = "match-demo"
[[activity.buttons]]
label = "Project"
url = "https://example.com"
"#;
        dir.write("profiles/work.toml", &format!("{PROFILE}{activity}"));
        let options = load_profile(&dir.0, Some("work")).unwrap();
        assert_eq!(options.activity.details.as_deref(), Some("Editing"));
        assert_eq!(options.activity.party.size, Some([2, 5]));
        assert_eq!(options.activity.buttons()[0].label, "Project");
        assert_eq!(
            options.activity.secrets.match_id.as_deref(),
            Some("match-demo")
        );
    }

    #[test]
    fn rejects_missing_profiles_and_invalid_profile_names() {
        let dir = Directory::new();
        for name in ["../work", "nested/work", "", "."] {
            assert_eq!(
                load_profile(&dir.0, Some(name)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            load_profile(&dir.0, Some("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn rejects_corrupt_documents_versions_and_invalid_values() {
        let dir = Directory::new();
        dir.write("profiles/work.toml", PROFILE);
        for bad in [
            "schema_version = [",
            "schema_version = 2",
            "schema_version = 1\nunknown = 1",
        ] {
            dir.write("config.toml", bad);
            let error = load_profile(&dir.0, Some("work")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("config.toml"));
        }

        dir.write("config.toml", "schema_version = 1");
        for bad in [
            "schema_version = 1\napplication_id = 'abc'".to_owned(),
            format!("{PROFILE}duration_seconds = 0"),
            format!("{PROFILE}\n[activity.timestamps]\nstart = 200\nend = 100"),
            format!("{PROFILE}\n[activity]\nunknown = true"),
        ] {
            dir.write("profiles/work.toml", &bad);
            let error = load_profile(&dir.0, Some("work")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("work.toml"));
        }
    }
}
