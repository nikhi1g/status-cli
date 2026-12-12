//! A single saved naming toggle, shared by live processes through native file locks.
use std::{env, ffi::OsString, fs::{self, File, OpenOptions}, io::{self, Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}};

/// `name` in this program's configuration directory; a relative base would depend on the caller's
/// directory, so it counts as unset.
pub(crate) fn config_path(name: &str) -> io::Result<PathBuf> {
    config_path_from(env::var_os("XDG_CONFIG_HOME"), env::var_os("HOME"), name)
}

fn config_path_from(config: Option<OsString>, home: Option<OsString>, name: &str) -> io::Result<PathBuf> {
    let absolute = |path: Option<OsString>| path.map(PathBuf::from).filter(|path| path.is_absolute());
    absolute(config).or_else(|| absolute(home).map(|home| home.join(".config")))
        .map(|base| base.join("status").join(name))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "neither XDG_CONFIG_HOME nor HOME is an absolute path"))
}

pub(crate) fn path() -> io::Result<PathBuf> {
    config_path("smart-names")
}

fn read_state(file: &mut File) -> io::Result<bool> {
    let mut bytes = [0; 3];
    let mut used = 0;
    while used < bytes.len() {
        let read = file.read(&mut bytes[used..])?;
        if read == 0 { break; }
        used += read;
    }
    match &bytes[..used] {
        b"" | b"0\n" => Ok(false),
        b"1\n" => Ok(true),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "smart-names must contain 0 or 1 followed by a newline")),
    }
}

pub(crate) fn load(path: &Path) -> io::Result<bool> {
    let mut file = match crate::tree::open_regular(path) {
        Ok(file) => file,
        // A HOME such as /dev/null has no settings either.
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(false),
        Err(error) => return Err(error),
    };
    file.lock_shared()?;
    read_state(&mut file)
}

pub(crate) fn toggle(path: &Path) -> io::Result<bool> {
    fs::create_dir_all(path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing settings directory"))?)?;
    let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    // Opening a FIFO for reading and writing does not block, but reading it would.
    if !file.metadata()?.is_file() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")); }
    file.lock()?;
    let enabled = !read_state(&mut file)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(if enabled { b"1\n" } else { b"0\n" })?;
    file.set_len(2)?;
    file.sync_data()?;
    Ok(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_lives_under_xdg_config_home_then_home() {
        let path = |config: Option<&str>, home: Option<&str>| config_path_from(config.map(Into::into), home.map(Into::into), "settings").ok();
        assert_eq!(path(Some("/x"), Some("/h")), Some("/x/status/settings".into()));
        assert_eq!(path(Some("relative"), Some("/h")), Some("/h/.config/status/settings".into()));
        assert_eq!(path(None, Some("/h")), Some("/h/.config/status/settings".into()));
        for home in [None, Some("")] { assert_eq!(path(Some(""), home), None); }
        assert!(!load(Path::new("/dev/null/status/smart-names")).unwrap());
    }

    #[test]
    fn a_fifo_is_refused_without_blocking() {
        let path = env::temp_dir().join(format!("status-name-fifo-{}", std::process::id()));
        assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
        for action in [load, toggle] {
            let (sender, receiver) = std::sync::mpsc::channel();
            let fifo = path.clone();
            std::thread::spawn(move || sender.send(action(&fifo)));
            let result = receiver.recv_timeout(std::time::Duration::from_secs(10)).expect("a FIFO must not block");
            assert_eq!(result.unwrap_err().to_string(), "not a regular file");
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn preference_defaults_off_persists_and_serializes_concurrent_toggles() {
        let root = env::temp_dir().join(format!("status-name-preference-{}", std::process::id()));
        let path = root.join("smart-names");
        assert!(!load(&path).unwrap());
        assert!(toggle(&path).unwrap());
        assert!(load(&path).unwrap());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let path = &path;
                scope.spawn(move || { for _ in 0..5 { toggle(path).unwrap(); } });
            }
        });
        assert!(load(&path).unwrap(), "twenty concurrent toggles must not lose updates");
        assert!(!toggle(&path).unwrap());
        assert!(!load(&path).unwrap());
        fs::write(&path, b"invalid").unwrap();
        assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(toggle(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"invalid", "a malformed preference must not be overwritten");
        fs::remove_dir_all(root).unwrap();
    }
}
