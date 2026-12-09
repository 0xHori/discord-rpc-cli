use std::env;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

const OVERRIDE: &str = "DISCORD_RPC_SOCKET";
const FLATPAK_DIRECTORY: &str = "app/com.discordapp.Discord";

pub(super) struct SocketPaths {
    pub runtime: PathBuf,
    pub explicit: bool,
    paths: Vec<PathBuf>,
}

impl SocketPaths {
    pub fn from_environment() -> io::Result<Self> {
        Self::new(runtime_directory(), env::var_os(OVERRIDE))
    }

    fn new(runtime: PathBuf, override_path: Option<OsString>) -> io::Result<Self> {
        let explicit = override_path.is_some();
        let paths = if let Some(override_path) = override_path {
            let path = PathBuf::from(override_path);
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{OVERRIDE} must be an absolute Unix socket path"),
                ));
            }
            vec![path]
        } else {
            [runtime.clone(), runtime.join(FLATPAK_DIRECTORY)]
                .iter()
                .flat_map(|directory| {
                    (0..10).map(move |index| directory.join(format!("discord-ipc-{index}")))
                })
                .collect()
        };
        Ok(Self {
            runtime,
            explicit,
            paths,
        })
    }

    pub fn candidates(&self) -> Vec<&Path> {
        self.paths
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| {
                self.explicit
                    || !matches!(path.metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
            })
            .collect()
    }
}

pub(super) fn runtime_directory() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        // SAFETY: geteuid has no preconditions.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_endpoints_precede_flatpak_endpoints() {
        let paths = SocketPaths::new("/run/user/123".into(), None).unwrap();
        assert_eq!(paths.paths.len(), 20);
        assert_eq!(paths.paths[0], Path::new("/run/user/123/discord-ipc-0"));
        assert_eq!(paths.paths[9], Path::new("/run/user/123/discord-ipc-9"));
        assert_eq!(
            paths.paths[10],
            Path::new("/run/user/123/app/com.discordapp.Discord/discord-ipc-0")
        );
    }

    #[test]
    fn explicit_endpoint_is_the_only_candidate_and_must_be_absolute() {
        let runtime = PathBuf::from("/run/user/123");
        let path = Path::new("/some/socket");
        let paths = SocketPaths::new(runtime.clone(), Some(path.as_os_str().to_owned())).unwrap();
        assert!(paths.explicit);
        assert_eq!(paths.candidates(), vec![path]);
        assert!(SocketPaths::new(runtime, Some("relative/socket".into())).is_err());
    }
}
