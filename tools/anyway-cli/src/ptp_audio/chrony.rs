// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! Whether chrony is set to use the network card's clock: read from its
//! settings, as chrony.conf(5) describes them. Nothing of chrony's is ever
//! changed.

use std::path::{Path, PathBuf};

use super::careful;

/// Where the systems keep chrony's settings: Fedora and Arch, Debian.
const FILES: [&str; 2] = ["/etc/chrony.conf", "/etc/chrony/chrony.conf"];
/// Files read at most, and how deep one names another: chrony allows ten.
const MOST_FILES: usize = 200;
const DEEPEST: usize = 10;

/// How chrony would use the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Use {
    /// `refclock PHC`: it takes the time of day from the card's clock.
    TimeOfDay,
    /// `hwtimestamp`: it stamps NTP by the card's clock, and takes it to run
    /// free.
    Stamps,
}

/// One line that clashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Clash {
    pub(super) file: PathBuf,
    pub(super) line: usize,
    pub(super) how: Use,
}

/// What was read.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Settings {
    pub(super) clashes: Vec<Clash>,
    /// Files that are there and may not be read, or are not to be believed.
    pub(super) unread: Vec<PathBuf>,
}

struct Reader<'a> {
    /// In front of every path: `/`, but in tests.
    root: &'a Path,
    interfaces: &'a [String],
    /// Whether a device named is the card's clock.
    is_clock: &'a dyn Fn(&Path) -> bool,
    settings: Settings,
    read: usize,
}

/// Reads chrony's settings below `root` (`/`): what clashes with the clock
/// `is_clock` knows and the `interfaces` on it. `given`: the files that a
/// running chronyd was started with (`-f`).
pub(super) fn read(
    root: &Path,
    given: &[PathBuf],
    interfaces: &[String],
    is_clock: &dyn Fn(&Path) -> bool,
) -> Settings {
    let mut reader = Reader {
        root,
        interfaces,
        is_clock,
        settings: Settings::default(),
        read: 0,
    };
    let mut files: Vec<PathBuf> = FILES.iter().map(PathBuf::from).collect();
    for file in given {
        if !files.contains(file) {
            files.push(file.clone());
        }
    }
    for file in files {
        reader.file(&file, 0);
    }
    let mut settings = reader.settings;
    settings.clashes.dedup();
    settings
}

impl Reader<'_> {
    fn real(&self, path: &Path) -> PathBuf {
        self.root.join(path.strip_prefix("/").unwrap_or(path))
    }

    fn file(&mut self, path: &Path, depth: usize) {
        if self.read >= MOST_FILES || depth > DEEPEST {
            return;
        }
        self.read += 1;
        let text = match careful::settings(&self.real(path), "chronyd") {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                self.settings.unread.push(path.to_path_buf());
                return;
            }
        };
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.starts_with(['!', ';', '#', '%']) {
                continue;
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            let Some((directive, values)) = words.split_first() else {
                continue;
            };
            let how = match directive.to_ascii_lowercase().as_str() {
                "refclock" => self.is_the_clock(values).then_some(Use::TimeOfDay),
                "hwtimestamp" => values
                    .first()
                    .is_some_and(|name| *name == "*" || self.interfaces.iter().any(|i| i == name))
                    .then_some(Use::Stamps),
                "include" => {
                    for pattern in values.iter().take(1) {
                        self.matching(Path::new(pattern), depth);
                    }
                    None
                }
                // A name in a later folder is passed over for one in an
                // earlier. Reading both finds more, never less.
                "confdir" => {
                    for folder in values {
                        self.matching(&Path::new(folder).join("*.conf"), depth);
                    }
                    None
                }
                _ => None,
            };
            if let Some(how) = how {
                self.settings.clashes.push(Clash {
                    file: path.to_path_buf(),
                    line: n + 1,
                    how,
                });
            }
        }
    }

    /// Whether a `refclock`'s values name the card's clock: `PHC
    /// /dev/ptp0`, with options after a colon.
    fn is_the_clock(&self, values: &[&str]) -> bool {
        let [driver, device, ..] = values else {
            return false;
        };
        let device = device.split(':').next().unwrap_or("");
        driver.eq_ignore_ascii_case("phc") && (self.is_clock)(Path::new(device))
    }

    /// Reads every file `pattern` names: `*` and `?` in its last part.
    fn matching(&mut self, pattern: &Path, depth: usize) {
        let (Some(folder), Some(last)) = (pattern.parent(), pattern.file_name()) else {
            return;
        };
        let last = last.to_string_lossy().into_owned();
        if !last.contains(['*', '?']) {
            return self.file(pattern, depth + 1);
        }
        let entries = match std::fs::read_dir(self.real(folder)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => return self.settings.unread.push(folder.to_path_buf()),
        };
        let mut names: Vec<String> = entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| matches(last.as_bytes(), name.as_bytes()))
            .collect();
        names.sort();
        for name in names {
            self.file(&folder.join(name), depth + 1);
        }
    }
}

fn matches(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.split_first(), name.split_first()) {
        (None, None) => true,
        (Some((b'*', rest)), _) => (0..=name.len()).any(|n| matches(rest, &name[n..])),
        (Some((b'?', pattern)), Some((_, name))) => matches(pattern, name),
        (Some((p, pattern)), Some((n, name))) => p == n && matches(pattern, name),
        _ => false,
    }
}

/// The files chronyd was started with, by the arguments of one process.
pub(super) fn files_given(args: &[&str]) -> Vec<PathBuf> {
    let after = |(n, arg): (usize, &&str)| match arg.strip_prefix("-f") {
        Some("") => args.get(n + 1).map(PathBuf::from),
        Some(file) => Some(PathBuf::from(file)),
        None => None,
    };
    args.iter().enumerate().filter_map(after).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("anyway-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn found(root: &Path, given: &[PathBuf]) -> Vec<(String, usize, Use)> {
        let is_clock = |device: &Path| device == Path::new("/dev/ptp0");
        read(root, given, &["eth0".to_string()], &is_clock)
            .clashes
            .into_iter()
            .map(|c| (c.file.display().to_string(), c.line, c.how))
            .collect()
    }

    #[test]
    fn a_system_as_it_comes_has_no_clash() {
        let root = folder(
            "chrony-plain",
            &[(
                "etc/chrony.conf",
                "pool 2.fedora.pool.ntp.org iburst\n#hwtimestamp *\n! refclock PHC /dev/ptp0\n\
                 driftfile /var/lib/chrony/drift\nmakestep 1.0 3\n",
            )],
        );
        assert_eq!(found(&root, &[]), []);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(found(Path::new("/nowhere"), &[]), []);
    }

    #[test]
    fn a_clash_is_found_by_file_and_line_wherever_it_stands() {
        let root = folder(
            "chrony-clash",
            &[
                (
                    "etc/chrony/chrony.conf",
                    "confdir /etc/chrony/conf.d /run/more\ninclude /etc/extra.conf\n\
                     refclock PHC /dev/ptp1 poll 2\nHWTimestamp eth1\n",
                ),
                (
                    "etc/chrony/conf.d/a.conf",
                    "\n  RefClock phc /dev/ptp0:nocrossts poll 0\n",
                ),
                ("etc/chrony/conf.d/b.txt", "hwtimestamp *\n"),
                ("run/more/c.conf", "hwtimestamp * minpoll 0\n"),
                // One that names itself ends.
                (
                    "etc/extra.conf",
                    "include /etc/extra.conf\nhwtimestamp eth0\n",
                ),
                ("srv/own.conf", "refclock PHC /dev/ptp0\n"),
            ],
        );
        let mut all = found(&root, &[PathBuf::from("/srv/own.conf")]);
        all.dedup();
        assert!(all.contains(&("/etc/chrony/conf.d/a.conf".into(), 2, Use::TimeOfDay)));
        assert!(all.contains(&("/run/more/c.conf".into(), 1, Use::Stamps)));
        assert!(all.contains(&("/etc/extra.conf".into(), 2, Use::Stamps)));
        assert!(all.contains(&("/srv/own.conf".into(), 1, Use::TimeOfDay)));
        let files: std::collections::BTreeSet<_> = all.iter().map(|(file, ..)| file).collect();
        assert_eq!(files.len(), 4, "{all:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The reviewer's: a pipe named by a program that calls itself chronyd.
    #[test]
    fn what_is_no_file_of_settings_is_not_waited_for_and_is_named() {
        let root = folder("chrony-pipe", &[]);
        let name = std::ffi::CString::new(root.join("pipe").to_str().unwrap()).unwrap();
        // SAFETY: a path that ends with a zero.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let pipe = PathBuf::from("/pipe");
        let start = std::time::Instant::now();
        let read = read(&root, std::slice::from_ref(&pipe), &[], &|_| true);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(read.unread, [pipe]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_files_of_a_running_chronyd_are_known() {
        let given = files_given(&["/usr/sbin/chronyd", "-n", "-f", "/srv/a.conf", "-f/srv/b"]);
        assert_eq!(given, [PathBuf::from("/srv/a.conf"), "/srv/b".into()]);
        assert_eq!(files_given(&["chronyd", "-F", "2"]), Vec::<PathBuf>::new());
    }
}
