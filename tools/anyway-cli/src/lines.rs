// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! What a command says while it sends or plays, written by threads of
//! their own ([`Lines`]): a terminal that is paused (Ctrl-S), or a pipe that
//! nobody reads, holds up whoever writes to it, for good if need be, and
//! must not hold up the sound.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The most lines kept while an output is not taken: past it the oldest go,
/// and are counted.
const MOST_LINES: usize = 256;

/// How long the end of a command waits in all for what was said to be
/// written.
const FINISH: Duration = Duration::from_secs(1);

/// Waits until `done`, by `give_up` at the latest: whether it was.
fn wait_until(give_up: Instant, mut done: impl FnMut() -> bool) -> bool {
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= give_up {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Waits for a thread that writes to end, for [`FINISH`]: one whose output
/// is not taken is left to end with the program.
pub fn let_finish(thread: JoinHandle<()>) {
    if wait_until(Instant::now() + FINISH, || thread.is_finished()) {
        let _ = thread.join();
    }
}

/// What the command says on standard error while no [`Lines`] are at hand:
/// as it starts, and from threads that keep no time.
static SAID: Mutex<Option<Output>> = Mutex::new(None);

fn said() -> MutexGuard<'static, Option<Output>> {
    SAID.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Says a line on standard error without waiting for it to be taken. See
/// [`say!`]. (With no thread to be had for it, it is written here.)
pub fn say_line(line: String) {
    let mut said = said();
    if said.is_none() {
        *said = Output::start("stderr", io::stderr()).ok();
    }
    match said.as_mut() {
        Some(output) => {
            output.push(line, false);
            output.hand_over();
        }
        None => {
            let _ = writeln!(io::stderr(), "{line}");
        }
    }
}

/// `eprintln!`, but for one thing: it does not wait for a terminal that is
/// paused or a pipe that nobody reads. The program's end waits for what was
/// said ([`finish_said`]).
macro_rules! say {
    ($($text:tt)*) => { $crate::lines::say_line(format!($($text)*)) };
}
pub(crate) use say;

/// Waits until what was said is written, for [`FINISH`] at most: before the
/// program ends.
pub fn finish_said() {
    let output = said().take();
    if let Some(mut output) = output {
        output.finish(Instant::now() + FINISH);
    }
}

/// Says a program's last words on standard error, waiting for them as
/// [`let_finish`] does.
pub fn last_words(line: String) {
    say_line(line);
    finish_said();
}

#[derive(Default)]
struct Waiting {
    /// What happened: each is written, in order.
    lines: VecDeque<String>,
    /// The newest status line: one not written yet is replaced.
    status: Option<String>,
    /// Lines let go since the last was written.
    missed: u64,
    /// What was taken from here is being written.
    writing: bool,
    stop: bool,
}

impl Waiting {
    fn push(&mut self, line: String, status: bool) {
        if status {
            self.status = Some(line);
            return;
        }
        if self.lines.len() >= MOST_LINES {
            self.lines.pop_front();
            self.missed += 1;
        }
        self.lines.push_back(line);
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.status.is_none()
    }
}

#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting>,
    wake: Condvar,
    /// Whoever read it is gone.
    closed: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One output, with the thread that writes it.
struct Output {
    shared: Arc<Shared>,
    /// What could not be handed over, the lock being held that moment: goes
    /// with the next.
    owed: Vec<(String, bool)>,
    thread: Option<JoinHandle<()>>,
}

impl Output {
    fn start(name: &str, mut to: impl Write + Send + 'static) -> io::Result<Output> {
        let shared = Arc::new(Shared::default());
        let thread = std::thread::Builder::new().name(name.to_string()).spawn({
            let shared = shared.clone();
            move || {
                // One started by a real-time thread would be one too.
                anyway_stream::realtime::demote_current_thread();
                write_out(&shared, &mut to)
            }
        })?;
        Ok(Output {
            shared,
            owed: Vec::new(),
            thread: Some(thread),
        })
    }

    /// Never waits: the writer holds the lock only to take what there is,
    /// and it is only tried for.
    fn push(&mut self, line: String, status: bool) {
        self.owed.push((line, status));
        let mut waiting = match self.shared.waiting.try_lock() {
            Ok(waiting) => waiting,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        for (line, status) in self.owed.drain(..) {
            waiting.push(line, status);
        }
        drop(waiting);
        self.shared.wake.notify_one();
    }

    /// Whether all it was given is written.
    fn written(&self) -> bool {
        let waiting = self.shared.lock();
        self.owed.is_empty() && waiting.is_empty() && !waiting.writing
    }

    /// Hands over what is owed, for the lock is free soon.
    fn hand_over(&mut self) {
        let mut waiting = self.shared.lock();
        for (line, status) in self.owed.drain(..) {
            waiting.push(line, status);
        }
        drop(waiting);
        self.shared.wake.notify_one();
    }

    fn finish(&mut self, give_up: Instant) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        let mut waiting = self.shared.lock();
        for (line, status) in self.owed.drain(..) {
            waiting.push(line, status);
        }
        waiting.stop = true;
        drop(waiting);
        self.shared.wake.notify_one();
        // One whose output is not taken is left to end with the program.
        if wait_until(give_up, || thread.is_finished()) {
            let _ = thread.join();
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.finish(Instant::now() + FINISH);
    }
}

/// The writer's thread: what waits, as it comes, until told to stop with
/// nothing left, or its reader is gone. A line that cannot be written for
/// another reason (a log on a full disk) is lost, and no more.
fn write_out(shared: &Shared, to: &mut impl Write) {
    loop {
        let mut waiting = shared.lock();
        waiting.writing = false;
        while waiting.is_empty() && !waiting.stop {
            waiting = shared
                .wake
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if waiting.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut waiting.lines);
        let missed = std::mem::take(&mut waiting.missed);
        let status = waiting.status.take();
        waiting.writing = true;
        drop(waiting);
        let missed = (missed > 0)
            .then(|| format!("({missed} lines before this are left out: the output was not read)"));
        for line in missed.into_iter().chain(lines).chain(status) {
            let written = to
                .write_all(format!("{line}\n").as_bytes())
                .and_then(|()| to.flush());
            if written.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe) {
                shared.closed.store(true, Ordering::Relaxed);
                shared.lock().writing = false;
                return;
            }
        }
    }
}

/// The command's two outputs, for a thread that keeps time: nothing here
/// waits for them. Made before the thread asks for real-time scheduling,
/// which the writers would inherit.
pub struct Lines {
    out: Output,
    err: Output,
    /// What is left of [`FINISH`] to wait at the end.
    patience: Duration,
}

impl Lines {
    /// What was said before goes on, ahead of what these say.
    pub fn start() -> io::Result<Lines> {
        let err = match said().take() {
            Some(output) => output,
            None => Output::start("stderr", io::stderr())?,
        };
        Ok(Lines {
            out: Output::start("stdout", io::stdout())?,
            err,
            patience: FINISH,
        })
    }

    /// Something that happened, on standard error.
    pub fn say(&mut self, line: impl Into<String>) {
        self.err.push(line.into(), false);
    }

    /// The status line, on standard output, or on standard error
    /// (`to_stderr`): in place of the last if that is not written yet.
    pub fn status(&mut self, line: String, to_stderr: bool) {
        let output = if to_stderr {
            &mut self.err
        } else {
            &mut self.out
        };
        output.push(line, true);
    }

    /// Whoever read one of the outputs is gone (a closed pipe). Not one that
    /// only does not read.
    pub fn closed(&self) -> bool {
        [&self.out, &self.err]
            .iter()
            .any(|output| output.shared.closed.load(Ordering::Relaxed))
    }

    /// A line on standard output that is not a status line: never left out
    /// for a newer one.
    pub fn print(&mut self, line: String) {
        self.out.push(line, false);
    }

    /// For the end, when no time is kept any more: waits until what was
    /// said is written, so that what comes next on the other output comes
    /// after it. For a second in all, [`Lines::finish`] included: an output
    /// that is not taken does not keep the command from ending.
    pub fn settle(&mut self) {
        let began = Instant::now();
        for output in [&mut self.err, &mut self.out] {
            output.hand_over();
        }
        let written = || self.err.written() && self.out.written();
        wait_until(began + self.patience, || self.closed() || written());
        self.patience = self.patience.saturating_sub(began.elapsed());
    }

    /// [`Lines::settle`], and the writers end.
    pub fn finish(mut self) {
        self.settle();
        let give_up = Instant::now() + self.patience;
        self.err.finish(give_up);
        self.out.finish(give_up);
    }
}

/// When the next status line is due, the last having been due at `due` and
/// printed at `now`: a second on, or, after the machine was held up, a
/// second from now, not one line for each second missed.
pub fn next_due(due: i64, now: i64) -> i64 {
    const SECOND: i64 = 1_000_000_000;
    match due + SECOND {
        next if next > now => next,
        _ => now + SECOND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An output that takes nothing until `open`, and keeps what it took.
    #[derive(Clone, Default)]
    struct Gate {
        open: Arc<AtomicBool>,
        taken: Arc<Mutex<Vec<u8>>>,
        fails: Option<io::ErrorKind>,
    }

    impl Write for Gate {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            while !self.open.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            if let Some(kind) = self
                .fails
                .take_if(|kind| *kind != io::ErrorKind::BrokenPipe)
            {
                return Err(kind.into());
            }
            if let Some(kind) = self.fails {
                return Err(kind.into());
            }
            self.taken.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Gate {
        fn text(&self) -> String {
            String::from_utf8(self.taken.lock().unwrap().clone()).unwrap()
        }
    }

    #[test]
    fn an_output_not_taken_holds_nobody_up_and_gives_the_newest_when_it_is() {
        let gate = Gate::default();
        let mut output = Output::start("test", gate.clone()).unwrap();
        output.push("first".into(), false);
        let began = Instant::now();
        while !output.shared.lock().is_empty() {
            assert!(began.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        // The writer is held in "first" now.
        let began = Instant::now();
        for n in 0..1_000 {
            output.push(format!("line {n}"), false);
            output.push(format!("status {n}"), true);
        }
        // The writer is held until after this: one that waited for it would
        // stand here for good.
        assert!(began.elapsed() < Duration::from_secs(20));
        assert_eq!(output.shared.lock().lines.len(), MOST_LINES);
        gate.open.store(true, Ordering::Relaxed);
        output.finish(Instant::now() + FINISH);
        let text = gate.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[..3],
            [
                "first",
                "(744 lines before this are left out: the output was not read)",
                "line 744"
            ]
        );
        assert_eq!(lines[lines.len() - 2..], ["line 999", "status 999"]);
        assert_eq!(lines.len(), 2 + MOST_LINES + 1);
    }

    #[test]
    fn the_end_waits_for_an_output_not_taken_for_a_second_only() {
        let gate = Gate::default();
        let mut output = Output::start("test", gate.clone()).unwrap();
        output.push("never read".into(), false);
        let began = Instant::now();
        output.finish(began + FINISH);
        let took = began.elapsed();
        assert!(took >= FINISH && took < FINISH * 10, "{took:?}");
        gate.open.store(true, Ordering::Relaxed);
    }

    #[test]
    fn a_reader_gone_is_seen_and_a_full_disk_costs_its_line_only() {
        for (fails, closed, text) in [
            (io::ErrorKind::BrokenPipe, true, ""),
            (io::ErrorKind::StorageFull, false, "b\n"),
        ] {
            let gate = Gate {
                fails: Some(fails),
                ..Gate::default()
            };
            gate.open.store(true, Ordering::Relaxed);
            let mut output = Output::start("test", gate.clone()).unwrap();
            output.push("a".into(), false);
            output.push("b".into(), false);
            output.finish(Instant::now() + FINISH);
            assert_eq!(output.shared.closed.load(Ordering::Relaxed), closed);
            assert_eq!(gate.text(), text);
        }
    }

    #[test]
    fn a_stall_costs_its_status_lines() {
        const S: i64 = 1_000_000_000;
        assert_eq!(next_due(10 * S, 10 * S + 5), 11 * S);
        assert_eq!(next_due(10 * S, 50 * S), 51 * S);
    }
}
