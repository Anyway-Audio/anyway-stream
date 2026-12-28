// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What root does with things that other users may have had a hand in: files
//! that somebody names, folders on the way to a program, commands of the
//! system, and a second one of these commands at the same time. Nothing here
//! waits for another user, nor believes one.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyway_stream::phc_tools::linux::may_run;

/// The most that is read of a file with settings.
const LARGEST: u64 = 1 << 20;

/// Reads a file with the settings of the system's program `program`, that
/// somebody may have named to deceive: only a plain file, of root's or of that
/// program's user, that nobody else may write, and of 1 MiB at most.
///
/// It is looked at before it is opened: to open a pipe can wait for ever, and
/// to open some devices does something.
pub(super) fn settings(path: &Path, program: &str) -> io::Result<Vec<u8>> {
    let found = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)?;
    let about = found.metadata()?;
    let others = about.mode() & 0o002 != 0 || about.mode() & 0o020 != 0 && about.gid() != 0;
    if !about.is_file() || about.len() > LARGEST || others || !may_run(program, about.uid()) {
        return Err(io::Error::other("not a file of the system's settings"));
    }
    read_again(&found, LARGEST)
}

/// The contents of the very file that `found` was opened as (`O_PATH`),
/// whatever stands at its name by now.
fn read_again(found: &File, most: u64) -> io::Result<Vec<u8>> {
    let file = File::open(format!("/proc/self/fd/{}", found.as_raw_fd()))?;
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Reads one of the files that `on` writes, whoever put it there by now;
/// `None` when it is no plain file. 1 GiB at most.
pub(super) fn plain(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let found = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)?;
    if !found.metadata()?.is_file() {
        return Ok(None);
    }
    read_again(&found, 1 << 30).map(Some)
}

/// Reads a short file that a program of ours keeps in `/run`: a plain one, not
/// followed if it is a link, nor waited for.
pub(super) fn said_by(path: &Path) -> io::Result<String> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a plain file"));
    }
    let mut text = String::new();
    file.take(64 * 1024).read_to_string(&mut text)?;
    Ok(text)
}

/// How a file or folder may be used by others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Kept {
    pub(super) user: u32,
    pub(super) mode: u32,
    pub(super) is_link: bool,
}

impl Kept {
    pub(super) fn of(path: &Path) -> Option<Kept> {
        let about = std::fs::symlink_metadata(path).ok()?;
        Some(Kept {
            user: about.uid(),
            mode: about.mode() & 0o7777,
            is_link: about.is_symlink(),
        })
    }

    fn is_roots_alone(self) -> bool {
        // A link has no rights of its own.
        self.user == 0 && (self.is_link || self.mode & 0o022 == 0)
    }
}

/// Every folder and link one goes through from `/` to `path`, and `path`: who
/// may change one of them decides what stands there. `real` gives where a path
/// is (itself, but in tests).
pub(super) fn way_to(real: &dyn Fn(&Path) -> PathBuf, path: &str) -> Vec<PathBuf> {
    /// As many links as the system follows.
    const LINKS: usize = 40;
    let mut way = vec![PathBuf::from("/")];
    let mut at = PathBuf::from("/");
    let parts = |path: &Path| -> VecDeque<OsString> {
        let named = path.components().filter(|part| {
            use std::path::Component::{Normal, ParentDir};
            matches!(part, Normal(_) | ParentDir)
        });
        named.map(|part| part.as_os_str().to_os_string()).collect()
    };
    let mut left = parts(Path::new(path));
    let mut links = 0;
    while let Some(part) = left.pop_front() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        if !way.contains(&next) {
            way.push(next.clone());
        }
        match std::fs::read_link(real(&next)) {
            Ok(target) if links < LINKS => {
                links += 1;
                if target.is_absolute() {
                    at = PathBuf::from("/");
                }
                let mut before = parts(&target);
                before.append(&mut left);
                left = before;
            }
            _ => at = next,
        }
    }
    way
}

/// Why `path` is not for root alone to change, if that is so: the first of
/// `way` that another user owns or may write in. What is not there yet is
/// passed over.
pub(super) fn not_roots_alone(
    way: &[PathBuf],
    kept: &dyn Fn(&Path) -> Option<Kept>,
) -> Option<PathBuf> {
    let open = |at: &&PathBuf| kept(at).is_some_and(|kept| !kept.is_roots_alone());
    way.iter().find(open).cloned()
}

/// A command of the system's, with nothing of this program's surroundings:
/// `sudo` may have let through what a user set, and the way to a program is
/// the first of it.
pub(super) fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env(
            "PATH",
            "/usr/sbin:/usr/bin:/sbin:/bin:/run/current-system/sw/bin",
        )
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Runs `command` for `limit` at most: what it printed, or its last words when
/// it fails.
pub(super) fn run(mut command: Command, limit: Duration) -> Result<String, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let child = command
        .spawn()
        .map_err(|error| format!("{program}: {error}"))?;
    let number = child.id();
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tell.send(child.wait_with_output());
    });
    match told.recv_timeout(limit) {
        Ok(Ok(done)) if done.status.success() => {
            Ok(String::from_utf8_lossy(&done.stdout).trim().to_string())
        }
        Ok(Ok(done)) => Err(String::from_utf8_lossy(&done.stderr).trim().to_string()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            // SAFETY: a signal to the child, which nobody has waited for yet.
            unsafe { libc::kill(number as libc::pid_t, libc::SIGKILL) };
            Err(format!("no end after {} s", limit.as_secs()))
        }
    }
}

/// Holds off another `on` or `off` while this one changes things. In a file
/// that only root can open, so that nobody else can hold it.
#[derive(Debug)]
pub(super) struct Alone {
    file: File,
    path: PathBuf,
}

impl Alone {
    /// `None` while another has it.
    pub(super) fn take(path: &Path) -> io::Result<Option<Alone>> {
        loop {
            let mut file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
            // The one before may have removed it in the meantime.
            let same = std::fs::metadata(path)
                .is_ok_and(|there| file.metadata().is_ok_and(|mine| mine.ino() == there.ino()));
            if same {
                file.set_len(0)?;
                write!(file, "{}", std::process::id())?;
                return Ok(Some(Alone {
                    file,
                    path: path.to_path_buf(),
                }));
            }
        }
    }

    /// Takes it from whoever has it: that process is ended, at once. Whatever
    /// it was at can be taken back from where it stopped.
    pub(super) fn take_over(path: &Path) -> io::Result<Alone> {
        for _ in 0..100 {
            if let Some(alone) = Alone::take(path)? {
                return Ok(alone);
            }
            let holder = || -> Option<libc::pid_t> {
                let number = std::fs::read_to_string(path).ok()?.parse().ok()?;
                (number > 1 && number != std::process::id() as libc::pid_t).then_some(number)
            };
            if let Some(number) = holder() {
                // SAFETY: gives a descriptor of that process, or -1.
                let process = unsafe { libc::syscall(libc::SYS_pidfd_open, number, 0) };
                if process >= 0 {
                    // SAFETY: a descriptor that nobody else has.
                    let process = unsafe { OwnedFd::from_raw_fd(process as i32) };
                    // Still held and still by that one: the number is of the
                    // process that was opened, and of no later one.
                    if Alone::take(path)?.is_none() && holder() == Some(number) {
                        // SAFETY: a signal to the process opened above.
                        unsafe {
                            libc::syscall(
                                libc::SYS_pidfd_send_signal,
                                process.as_raw_fd(),
                                libc::SIGKILL,
                                std::ptr::null::<libc::siginfo_t>(),
                                0,
                            )
                        };
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(io::Error::other(
            "another anyway ptp audio on or off works right now and cannot be ended",
        ))
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Instant;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("anyway-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn pipe(path: &Path) {
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a path that ends with a zero.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
    }

    /// The reviewer's: a pipe that nobody writes to, and /dev/zero.
    #[test]
    fn only_a_plain_file_of_settings_is_read_and_nothing_is_waited_for() {
        let folder = folder("settings");
        let at = |name: &str| folder.join(name);
        std::fs::write(at("good"), "refclock").unwrap();
        assert_eq!(settings(&at("good"), "chronyd").unwrap(), b"refclock");
        let start = Instant::now();
        pipe(&at("pipe"));
        std::fs::write(at("others"), "x").unwrap();
        let everybody = std::fs::Permissions::from_mode(0o666);
        std::fs::set_permissions(at("others"), everybody).unwrap();
        File::create(at("long"))
            .unwrap()
            .set_len(LARGEST + 1)
            .unwrap();
        std::os::unix::fs::symlink("/dev/zero", at("zero")).unwrap();
        for bad in ["pipe", "others", "long", "zero", "."] {
            let read = settings(&at(bad), "chronyd");
            assert!(read.is_err(), "{bad}");
            assert_ne!(read.unwrap_err().kind(), io::ErrorKind::NotFound, "{bad}");
        }
        assert_eq!(plain(&at("pipe")).unwrap(), None);
        assert_eq!(plain(&at("others")).unwrap().unwrap(), b"x");
        assert!(start.elapsed() < Duration::from_secs(5));
        let none = settings(&at("none"), "chronyd").unwrap_err();
        assert_eq!(none.kind(), io::ErrorKind::NotFound);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_way_to_a_file_goes_through_its_links() {
        let root = folder("way");
        std::fs::create_dir_all(root.join("var/opt/anyway")).unwrap();
        std::os::unix::fs::symlink("var/opt", root.join("opt")).unwrap();
        std::os::unix::fs::symlink("/var/opt/anyway", root.join("var/opt/a")).unwrap();
        std::os::unix::fs::symlink("round", root.join("round")).unwrap();
        let real = |path: &Path| root.join(path.strip_prefix("/").unwrap());
        let way = |path: &str| -> Vec<String> {
            let way = way_to(&real, path);
            way.iter().map(|at| at.display().to_string()).collect()
        };
        let whole = [
            "/",
            "/opt",
            "/var",
            "/var/opt",
            "/var/opt/a",
            "/var/opt/anyway",
            "/var/opt/anyway/bin",
        ];
        assert_eq!(way("/opt/a/bin"), whole);
        assert_eq!(way("/var/../var/opt"), ["/", "/var", "/var/opt"]);
        assert!(way("/round/x").len() < 5);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_way_is_roots_alone_only_when_every_part_is() {
        let way: Vec<PathBuf> = ["/", "/opt", "/opt/anyway"].map(PathBuf::from).into();
        let kept = |user, mode, is_link| Kept {
            user,
            mode,
            is_link,
        };
        let open = |opt: Option<Kept>| {
            not_roots_alone(&way, &|at| match at.to_str() {
                Some("/opt") => opt,
                Some("/") => Some(kept(0, 0o755, false)),
                _ => None,
            })
        };
        assert_eq!(open(None), None);
        assert_eq!(open(Some(kept(0, 0o755, false))), None);
        assert_eq!(open(Some(kept(0, 0o777, true))), None);
        for bad in [
            kept(1000, 0o755, false),
            kept(1000, 0o777, true),
            kept(0, 0o775, false),
            kept(0, 0o1777, false),
        ] {
            assert_eq!(open(Some(bad)), Some("/opt".into()), "{bad:?}");
        }
    }

    #[test]
    fn a_command_gets_nothing_of_the_surroundings_and_has_an_end() {
        assert!(std::env::var_os("HOME").is_some());
        let long = Duration::from_secs(60);
        let said = run(command("env"), long).unwrap();
        let names: Vec<&str> = said.lines().filter_map(|l| l.split('=').next()).collect();
        assert_eq!(names, ["LC_ALL", "PATH"], "{said}");
        let mut fails = command("sh");
        fails.args(["-c", "echo why >&2; exit 3"]);
        assert_eq!(run(fails, long).unwrap_err(), "why");
        let start = Instant::now();
        let mut hangs = command("sleep");
        hangs.arg("60");
        let why = run(hangs, Duration::from_millis(200)).unwrap_err();
        assert!(why.starts_with("no end"), "{why}");
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn only_one_at_a_time_works() {
        let folder = folder("alone");
        let path = folder.join("lock");
        let first = Alone::take(&path).unwrap().unwrap();
        assert!(Alone::take(&path).unwrap().is_none());
        drop(first);
        assert!(!path.exists());
        assert!(Alone::take(&path).unwrap().is_some());
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// An `off` never waits for an `on` that hangs.
    #[test]
    fn one_that_hangs_is_ended_and_not_waited_for() {
        let folder = folder("over");
        let path = folder.join("lock");
        // It writes its number as `Alone` does, and holds the file.
        let mut hangs = Command::new("flock")
            .arg("--close")
            .arg(&path)
            .args(["sh", "-c", "printf $PPID > \"$0\"; exec sleep 20"])
            .arg(&path)
            .spawn()
            .unwrap();
        let start = Instant::now();
        let holds = |text: String| text == hangs.id().to_string();
        while !std::fs::read_to_string(&path).is_ok_and(holds) {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(10));
        }
        let ended = std::thread::spawn(move || hangs.wait().unwrap());
        let taken = Alone::take_over(&path).unwrap();
        assert!(ended.join().unwrap().code().is_none());
        drop(taken);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
