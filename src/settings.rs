//! The hand-written settings file: `name = value` lines, read once per process.
//!
//! A new setting is one row of [`SETTINGS`] plus the code that asks for its value; parsing,
//! problem reports, `--help` and `--settings` come from the table.
use std::{env, ffi::OsString, fs, io::{self, Read}, path::{Path, PathBuf}, sync::LazyLock};

use crate::{history::safe, model::LinkMode, tree::open_regular};

type Variable<'a> = &'a dyn Fn(&str) -> Option<OsString>;

pub(crate) struct Setting {
    name: &'static str,
    default: &'static str,
    /// The accepted values, as shown by `--help` and in a problem report.
    values: &'static str,
    help: &'static [&'static str],
    /// `Err` explains a rejection; `Err(None)` means the value is not one of `values`.
    check: fn(&str) -> Result<(), Option<&'static str>>,
    /// The environment variable deciding this setting now, with the value it implies.
    environment: fn(Variable) -> Option<(&'static str, String)>,
    /// Whether that variable beats the file. `editor` is the exception: $VISUAL and $EDITOR are
    /// what every program shares, the file is specific to this one.
    environment_first: bool,
}

pub(crate) static SETTINGS: [Setting; 4] = [
    Setting {
        name: "timezone", default: "local", values: "local or an IANA zone name such as America/Los_Angeles",
        help: &["Zone of every date shown. local is the system zone. TZ overrides it."],
        check: |value| if value == "local" { Ok(()) } else { check_zone(value, &zone_directories()) },
        environment: |variable| variable("TZ").map(|zone| if zone.is_empty() { ("TZ, empty", "UTC".into()) }
            else { ("TZ", zone.to_string_lossy().into_owned()) }),
        environment_first: true,
    },
    Setting {
        name: "links", default: "osc8", values: "osc8, semantic or never",
        help: &["Default link mode on a terminal; --links overrides it. TERM=dumb and TERM=linux get none."],
        check: |value| LinkMode::from_str(value).map(|_| ()).ok_or(None),
        environment: |variable| variable("TERM").filter(|term| term == "dumb" || term == "linux").map(|_| ("TERM", "never".into())),
        environment_first: true,
    },
    Setting {
        name: "color", default: "auto", values: "auto, truecolor, 256 or never",
        help: &["auto follows COLORTERM, with 256 in GNU screen; set truecolor or 256 when that guess is wrong.",
            "NO_COLOR and TERM=dumb override it. It never colors output that is not a terminal."],
        check: |value| matches!(value, "auto" | "truecolor" | "256" | "never").then_some(()).ok_or(None),
        environment: |variable| variable("NO_COLOR").filter(|value| !value.is_empty()).map(|_| ("NO_COLOR", "never".into()))
            .or_else(|| variable("TERM").filter(|term| term == "dumb").map(|_| ("TERM", "never".into()))),
        environment_first: true,
    },
    Setting {
        name: "editor", default: "nvim", values: "a command",
        help: &["Used only by cmux-tab-open (macOS), which opens clicked files. The file beats $VISUAL,", "then $EDITOR, then nvim."],
        check: |value| (!value.is_empty()).then_some(()).ok_or(None),
        environment: |variable| ["VISUAL", "EDITOR"].into_iter()
            .find_map(|name| variable(name).filter(|value| !value.is_empty()).map(|value| (name, value.to_string_lossy().into_owned()))),
        environment_first: false,
    },
];

/// Where this process's C library looks for zone files; only glibc honors `TZDIR`.
fn zone_directories() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        ["/var/db/timezone/zoneinfo", "/usr/share/zoneinfo"].map(PathBuf::from).into()
    } else if cfg!(target_env = "musl") {
        ["/usr/share/zoneinfo", "/share/zoneinfo", "/etc/zoneinfo"].map(PathBuf::from).into()
    } else {
        vec![env::var_os("TZDIR").filter(|path| !path.is_empty()).map_or_else(|| "/usr/share/zoneinfo".into(), PathBuf::from)]
    }
}

/// The C library silently shows UTC for an unknown zone, so only a real zone file counts. Names
/// match their stored spelling, so a file that works on a case-insensitive disk works anywhere.
fn check_zone(name: &str, directories: &[PathBuf]) -> Result<(), Option<&'static str>> {
    if !directories.iter().any(|directory| directory.is_dir()) {
        return Err(Some("no time zone database on this system"));
    }
    let found = directories.iter().any(|directory| {
        let mut path = directory.clone();
        let stored = name.split('/').all(|part| {
            let listed = fs::read_dir(&path).is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name() == part));
            path.push(part);
            listed
        });
        let mut magic = [0; 4];
        stored && open_regular(&path).and_then(|mut file| file.read_exact(&mut magic)).is_ok() && magic == *b"TZif"
    });
    if found { Ok(()) } else { Err(None) }
}

const SIZE_LIMIT: u64 = 64 * 1024;

/// A path for the terminal: its control characters come from the environment, so escape them.
fn shown(path: &Path) -> String {
    safe(&path.to_string_lossy())
}

#[derive(Default)]
struct Settings {
    found: bool,
    /// Accepted lines in file order (the last one wins): name, value, line number.
    values: Vec<(&'static str, String, usize)>,
    problems: Vec<String>,
}

impl Settings {
    fn value(&self, name: &str) -> Option<(&str, usize)> {
        self.values.iter().rev().find(|(known, ..)| *known == name).map(|(_, value, line)| (value.as_str(), *line))
    }

    fn parse(path: &Path, text: &str) -> Self {
        let mut settings = Self { found: true, ..Self::default() };
        for (index, line) in text.strip_prefix('\u{feff}').unwrap_or(text).lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            let problem = match line.split_once('=').map(|(name, value)| (name.trim(), value.trim())) {
                None => format!("expected 'name = value', found '{}'", safe(line)),
                Some((name, value)) => match SETTINGS.iter().find(|setting| setting.name == name) {
                    None => format!("unknown setting '{}'", safe(name)),
                    Some(setting) => match (setting.check)(value) {
                        Ok(()) => {
                            settings.values.push((setting.name, value.to_owned(), index + 1));
                            continue;
                        }
                        Err(Some(reason)) => format!("cannot use {name} '{}': {reason}", safe(value)),
                        Err(None) => format!("invalid {name} '{}': expected {}", safe(value), setting.values),
                    },
                },
            };
            settings.problems.push(format!("{}:{}: {problem}; line ignored", shown(path), index + 1));
        }
        settings
    }

    /// `path` is the resolved location, if any; without a file every default applies.
    fn read(path: Option<&Path>) -> Self {
        let Some(path) = path else { return Self::default(); };
        // Never a FIFO (opening one blocks) or a device, and never more than any real file needs.
        let read = open_regular(path).and_then(|file| {
            let mut bytes = Vec::new();
            file.take(SIZE_LIMIT + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > SIZE_LIMIT {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "larger than 64 KiB"));
            }
            Ok(bytes)
        });
        match read {
            Ok(bytes) => Self::parse(path, &String::from_utf8_lossy(&bytes)),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Self::default(),
            Err(error) => Self { problems: vec![format!("{}: {error}; using defaults", shown(path))], ..Self::default() },
        }
    }

    /// The value in effect and what decided it: flag, then environment, file and default.
    fn effective(&self, setting: &Setting, flag: Option<&str>, variable: Variable) -> (String, String) {
        if let Some(value) = flag { return (value.to_owned(), format!("flag --{}", setting.name)); }
        let environment = (setting.environment)(variable).map(|(name, value)| (value, format!("environment {name}")));
        let file = self.value(setting.name).map(|(value, line)| (value.to_owned(), format!("file line {line}")));
        let (first, second) = if setting.environment_first { (environment, file) } else { (file, environment) };
        first.or(second).unwrap_or_else(|| (setting.default.to_owned(), "default".to_owned()))
    }
}

fn settings() -> &'static Settings {
    static SETTINGS_FILE: LazyLock<Settings> = LazyLock::new(|| Settings::read(path().ok().as_deref()));
    &SETTINGS_FILE
}

fn path() -> io::Result<PathBuf> {
    crate::preferences::config_path("settings")
}

/// The ignored lines of the file, each with its location: at most `limit`, then how many more.
pub(crate) fn problems(limit: usize) -> Vec<String> {
    summarize(&settings().problems, limit)
}

fn summarize(problems: &[String], limit: usize) -> Vec<String> {
    let mut lines: Vec<String> = problems.iter().take(limit).cloned().collect();
    if problems.len() > limit { lines.push(format!("{} more: status --settings", problems.len() - limit)); }
    lines
}

/// The zone to export as `TZ`: only a configured one, and never over an existing `TZ`.
pub(crate) fn timezone() -> Option<&'static str> {
    if env::var_os("TZ").is_some() { return None; }
    settings().value("timezone").map(|(zone, _)| zone).filter(|zone| *zone != "local")
}

pub(crate) fn links() -> Option<LinkMode> {
    settings().value("links").and_then(|(mode, _)| LinkMode::from_str(mode))
}

pub(crate) fn color() -> &'static str {
    settings().value("color").map_or("auto", |(color, _)| color)
}

/// `--settings`: the resolved file and every value in effect with its source.
pub(crate) fn print(links: Option<LinkMode>) {
    let settings = settings();
    match path() {
        Ok(path) if settings.found => println!("file: {}", shown(&path)),
        Ok(path) => println!("file: {} (not read; defaults apply)", shown(&path)),
        Err(error) => println!("file: none ({error}; defaults apply)"),
    }
    for setting in &SETTINGS {
        let flag = links.filter(|_| setting.name == "links").map(LinkMode::name);
        let (value, source) = settings.effective(setting, flag, &|name| env::var_os(name));
        println!("{} = {}  ({source})", setting.name, safe(&value));
    }
}

/// The `SETTINGS` section of `--help`.
pub(crate) fn print_help() {
    println!("SETTINGS");
    println!("      Optional file $XDG_CONFIG_HOME/status/settings, default ~/.config/status/settings.");
    println!("      Lines are name = value; blank lines and lines starting with # are skipped, and the last");
    println!("      line for a name wins. Unknown names and invalid values are reported and ignored.");
    println!("      Command-line flags override environment variables, which override the file, which");
    println!("      overrides the defaults. --settings prints the values in effect and their source.");
    for setting in &SETTINGS {
        println!();
        println!("      {} = {} (default {})", setting.name, setting.values, setting.default);
        for line in setting.help { println!("          {line}"); }
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Settings { Settings::parse(Path::new("/c/settings"), text) }

    fn setting(name: &str) -> &'static Setting { SETTINGS.iter().find(|setting| setting.name == name).unwrap() }

    #[test]
    fn lines_allow_comments_and_spacing_and_the_last_valid_one_wins() {
        let settings = parse("# a comment\n\n  links=never\r\n\tlinks =  semantic  \nlinks = maybe\neditor = code --wait\n");
        assert_eq!(settings.value("links"), Some(("semantic", 4)));
        assert_eq!(settings.value("editor"), Some(("code --wait", 6)));
        assert_eq!(settings.value("color"), None);
        assert_eq!(settings.problems, ["/c/settings:5: invalid links 'maybe': expected osc8, semantic or never; line ignored"]);
    }

    #[test]
    fn unknown_names_bad_values_and_malformed_lines_are_reported_with_their_line() {
        let settings = parse("colour = never\ncolor = Never\neditor =\ntimezone\n\x1b[31m = 1");
        assert!(settings.values.is_empty());
        assert_eq!(settings.problems, [
            "/c/settings:1: unknown setting 'colour'; line ignored",
            "/c/settings:2: invalid color 'Never': expected auto, truecolor, 256 or never; line ignored",
            "/c/settings:3: invalid editor '': expected a command; line ignored",
            "/c/settings:4: expected 'name = value', found 'timezone'; line ignored",
            "/c/settings:5: unknown setting '\\u{1b}[31m'; line ignored",
        ]);
    }

    #[test]
    fn zone_names_must_exist_in_the_zone_database() {
        let root = env::temp_dir().join(format!("status-zones-{}", std::process::id()));
        fs::create_dir_all(root.join("America")).unwrap();
        fs::write(root.join("America/Los_Angeles"), b"TZif2rest").unwrap();
        fs::write(root.join("README"), b"not a zone").unwrap();
        let directories = [PathBuf::from("/nonexistent"), root.clone()];
        assert_eq!(check_zone("America/Los_Angeles", &directories), Ok(()));
        for name in ["America", "README", "Mars/Base", "", "../America/Los_Angeles", "america/los_angeles", "America//Los_Angeles", root.join("America/Los_Angeles").to_str().unwrap()] {
            assert_eq!(check_zone(name, &directories), Err(None), "{name:?}");
        }
        assert_eq!(check_zone("UTC", &directories[..1]), Err(Some("no time zone database on this system")));
        assert!(parse("timezone = local").problems.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flags_beat_the_environment_which_beats_the_file_which_beats_the_default() {
        let file = parse("links = semantic\ncolor = 256\neditor = hx");
        let linux = |name: &str| (name == "TERM").then(|| OsString::from("linux"));
        let none = |_: &str| None;
        let shown = |(value, source): (String, String)| format!("{value} ({source})");
        let links = setting("links");
        assert_eq!(shown(file.effective(links, Some("osc8"), &linux)), "osc8 (flag --links)");
        assert_eq!(shown(file.effective(links, None, &linux)), "never (environment TERM)");
        assert_eq!(shown(file.effective(links, None, &none)), "semantic (file line 1)");
        assert_eq!(shown(Settings::default().effective(links, None, &none)), "osc8 (default)");
        let no_color = |name: &str| (name == "NO_COLOR").then(|| OsString::from("1"));
        assert_eq!(shown(file.effective(setting("color"), None, &no_color)), "never (environment NO_COLOR)");
        let zone = |name: &str| (name == "TZ").then(|| OsString::from("UTC"));
        assert_eq!(shown(file.effective(setting("timezone"), None, &zone)), "UTC (environment TZ)");
        let empty = |name: &str| (name == "TZ").then(OsString::new);
        assert_eq!(shown(file.effective(setting("timezone"), None, &empty)), "UTC (environment TZ, empty)");
        let visual = |name: &str| matches!(name, "VISUAL" | "EDITOR").then(|| OsString::from(name));
        assert_eq!(shown(file.effective(setting("editor"), None, &visual)), "hx (file line 3)");
        assert_eq!(shown(Settings::default().effective(setting("editor"), None, &visual)), "VISUAL (environment VISUAL)");
    }

    #[test]
    fn a_missing_file_means_defaults_and_an_unreadable_one_is_reported() {
        for path in [None, Some(Path::new("/nonexistent/settings")), Some(Path::new("/dev/null/settings"))] {
            let settings = Settings::read(path);
            assert!(!settings.found && settings.values.is_empty() && settings.problems.is_empty(), "{path:?}");
        }
        let root = env::temp_dir().join(format!("status-settings-\x1b-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let (fifo, large) = (root.join("fifo"), root.join("large"));
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        fs::write(&large, "#\n".repeat(40_000)).unwrap();
        for (path, reason) in [(&root, "not a regular file"), (&fifo, "not a regular file"), (&large, "larger than 64 KiB")] {
            let (sender, receiver) = std::sync::mpsc::channel();
            let opened = path.clone();
            std::thread::spawn(move || sender.send(Settings::read(Some(&opened)).problems));
            let problems = receiver.recv_timeout(std::time::Duration::from_secs(10)).expect("reading must not block");
            assert!(problems.len() == 1 && problems[0].ends_with(&format!(": {reason}; using defaults")), "{problems:?}");
            assert!(!problems[0].contains('\x1b'), "the path is escaped: {problems:?}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_byte_order_mark_is_skipped_and_many_problems_are_summarized() {
        let settings = parse("\u{feff}links = never\n");
        assert!(settings.problems.is_empty() && settings.value("links") == Some(("never", 1)));
        let problems = parse(&"x = 1\n".repeat(9)).problems;
        assert_eq!(summarize(&problems, 3)[2..], ["/c/settings:3: unknown setting 'x'; line ignored", "6 more: status --settings"]);
        assert_eq!(summarize(&problems[..3], 3).len(), 3);
        assert!(summarize(&[], 3).is_empty());
    }

    #[test]
    fn every_default_is_valid() {
        for setting in &SETTINGS { assert!((setting.check)(setting.default).is_ok(), "{}", setting.name); }
    }
}
