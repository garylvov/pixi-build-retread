//! Says on stderr what is running and for how long, so that no wait is without a reason. Every command uses this.
//!
//! In a log file a step is named once it has taken `NAMED_AFTER`, and what still runs is named again after `SILENCE` without a line.
//! On a terminal one line at the bottom is updated in place instead. Lines from `say` stay in both.

use std::{
    collections::BTreeMap,
    io::{IsTerminal, Read, Seek, SeekFrom, Write},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{LazyLock, Mutex, MutexGuard, Once, PoisonError, mpsc::RecvTimeoutError},
    time::{Duration, Instant},
};

const NAMED_AFTER: Duration = Duration::from_secs(5);
const SILENCE: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_secs(1);
/// How often a running program is looked at.
const LOOK: Duration = Duration::from_millis(500);
/// From how many bytes on it is said how much a program has written.
const WRITTEN_SHOWN: u64 = 100_000_000;
const LEVELS: [&str; 4] = ["TRACE ", "DEBUG ", "INFO ", "WARN "];
const SHOWN_OF_A_LINE: usize = 100;
/// How much of the end of a file is read for its last line.
const LAST_OUTPUT: u64 = 4096;
/// How many steps are named at once. The others are counted.
const NAMED_AT_ONCE: usize = 4;
/// `NAME<tab>TEXT` lines that programs started by retread add to this file: what NAME does now, nothing once it is done. Without
/// a name, the text is said.
pub const FILE_VARIABLE: &str = "RETREAD_PROGRESS";

struct Running {
    what: String,
    detail: String,
    since: Instant,
    named: bool,
}

struct State {
    next: u64,
    running: BTreeMap<u64, Running>,
    /// When the last line was printed.
    said: Instant,
    /// Whether the line at the bottom of the terminal is there.
    shown: bool,
}

static BEGUN: LazyLock<Instant> = LazyLock::new(Instant::now);
static STATE: LazyLock<Mutex<State>> =
    LazyLock::new(|| Mutex::new(State { next: 0, running: BTreeMap::new(), said: *BEGUN, shown: false }));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts the clock of the lines.
pub fn begin() {
    LazyLock::force(&STATE);
}

/// Prints a line that stays, with the time since retread started.
pub fn say(text: &str) {
    state().print(text);
}

/// Something that can take long. It ends when this is dropped.
pub struct Step(u64);

pub fn step(what: impl Into<String>) -> Step {
    static TICKER: Once = Once::new();
    TICKER.call_once(|| {
        std::thread::spawn(|| {
            let terminal = std::io::stderr().is_terminal();
            loop {
                std::thread::sleep(TICK);
                state().tick(terminal);
            }
        });
    });
    let mut state = state();
    let id = state.next;
    state.next += 1;
    state.running.insert(id, Running { what: what.into(), detail: String::new(), since: Instant::now(), named: false });
    Step(id)
}

impl Step {
    /// The next part of the same work, with a time of its own.
    pub fn next(&self, what: impl Into<String>) {
        if let Some(running) = state().running.get_mut(&self.0) {
            *running = Running { what: what.into(), detail: String::new(), since: Instant::now(), named: false };
        }
    }

    /// How far it is.
    pub fn detail(&self, detail: String) {
        if let Some(running) = state().running.get_mut(&self.0) {
            running.detail = detail;
        }
    }

    fn since(&self) -> Duration {
        state().running.get(&self.0).map_or(Duration::ZERO, |running| running.since.elapsed())
    }

    /// Ends it, with a line if it was long enough to wait for.
    pub fn done(self, result: &str) {
        let mut state = state();
        if let Some(running) = state.running.get(&self.0)
            && running.since.elapsed() >= NAMED_AFTER
        {
            let text = format!("{}: {result}, {}", running.what, clock(running.since.elapsed()));
            state.print(&text);
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        let mut state = state();
        state.running.remove(&self.0);
        // What comes now can be the output of a program that knows nothing of the line.
        if state.running.is_empty() {
            state.clear();
        }
    }
}

impl State {
    fn clear(&mut self) {
        if std::mem::take(&mut self.shown) {
            eprint!("\r\x1b[2K");
        }
    }

    fn print(&mut self, text: &str) {
        self.clear();
        eprintln!("{:>7}  {text}", clock(BEGUN.elapsed()));
        self.said = Instant::now();
    }

    fn tick(&mut self, terminal: bool) {
        if terminal {
            if self.running.is_empty() {
                return;
            }
            let line = format!("{:>7}  {}", clock(BEGUN.elapsed()), together(self.running.values()));
            // Some terminals say 0 because they do not know.
            let columns = rustix::termios::tcgetwinsize(std::io::stderr()).map_or(0, |size| usize::from(size.ws_col));
            let columns = if columns == 0 { 80 } else { columns };
            let line: String = line.chars().take(columns - 1).collect();
            eprint!("\r\x1b[2K{line}");
            let _ = std::io::stderr().flush();
            self.shown = true;
            return;
        }
        let silent = self.said.elapsed() >= SILENCE;
        let due = |running: &&Running| running.since.elapsed() >= NAMED_AFTER && (silent || !running.named);
        if !self.running.values().any(|running| due(&running)) {
            return;
        }
        let text = together(self.running.values().filter(due));
        self.running.values_mut().filter(|running| running.since.elapsed() >= NAMED_AFTER).for_each(|running| running.named = true);
        self.print(&format!("running: {text}"));
    }
}

/// The steps that run for the longest time first.
fn together<'a>(steps: impl Iterator<Item = &'a Running>) -> String {
    let mut steps: Vec<&Running> = steps.collect();
    steps.sort_by_key(|running| running.since);
    let more = steps.len().saturating_sub(NAMED_AT_ONCE);
    let mut parts: Vec<String> = steps
        .iter()
        .take(NAMED_AT_ONCE)
        .map(|running| {
            let detail = if running.detail.is_empty() { String::new() } else { format!(": {}", running.detail) };
            format!("{} {}{detail}", running.what, clock(running.since.elapsed()))
        })
        .collect();
    if more > 0 {
        parts.push(format!("and {more} more"));
    }
    parts.join("; ")
}

/// Minutes and seconds, with hours if there are any.
fn clock(time: Duration) -> String {
    let seconds = time.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

/// Runs a program and says how far it is, see `follow`. `look` gets the file with all that it printed so far. Returns that text.
pub fn output(command: &mut Command, step: &Step, look: &mut dyn FnMut(&Path) -> Option<String>) -> std::io::Result<(ExitStatus, String)> {
    let news = tempfile::NamedTempFile::new()?;
    let printed = tempfile::NamedTempFile::new()?;
    // Both append, so that neither writes over the other.
    let out = std::fs::OpenOptions::new().append(true).open(printed.path())?;
    let mut child = command.env(FILE_VARIABLE, news.path()).stdin(Stdio::null()).stderr(out.try_clone()?).stdout(out).spawn()?;
    let status = follow(&mut child, step, Some(news.path()), &mut || look(printed.path()))?;
    Ok((status, String::from_utf8_lossy(&std::fs::read(printed.path())?).into_owned()))
}

/// The start of the last line in a file that something still writes to, without the level of a log.
pub fn last_line(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(LAST_OUTPUT))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().rev().map(str::trim).find(|line| !line.is_empty())?;
    let line = LEVELS.iter().find_map(|level| line.strip_prefix(level)).unwrap_or(line).trim_start();
    Some(line.chars().filter(|c| !c.is_control()).take(SHOWN_OF_A_LINE).collect())
}

/// Waits for a program and shows how far it is: what it writes to `file`, see `FILE_VARIABLE`, and what `look` finds.
pub fn follow(child: &mut Child, step: &Step, file: Option<&Path>, look: &mut dyn FnMut() -> Option<String>) -> std::io::Result<ExitStatus> {
    let mut news = file.map(std::fs::File::open).transpose()?;
    let process = child.id();
    let (send, ended) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        // So that nothing is lost between its end and the next look.
        scope.spawn(move || send.send(child.wait()));
        let mut read = 0;
        let mut now: BTreeMap<String, (String, Instant)> = BTreeMap::new();
        let mut looked: Option<Instant> = None;
        let mut seen: Option<String> = None;
        loop {
            let status = ended.recv_timeout(LOOK);
            if let Some(news) = &mut news {
                read += tell(news, read, &mut now)?;
            }
            match status {
                Ok(status) => return status,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(std::io::Error::other("nothing waits for the program")),
            }
            // Counting files on network storage is not free.
            if looked.is_none_or(|at| at.elapsed() >= NAMED_AFTER) && step.since() >= NAMED_AFTER / 2 {
                seen = look();
                looked = Some(Instant::now());
            }
            let programs = now.iter().map(|(name, (text, since))| format!("{name} {}: {text}", clock(since.elapsed())));
            // Packages are only in place after all of them are downloaded.
            let written = written_by(process).filter(|bytes| *bytes >= WRITTEN_SHOWN).map(|bytes| format!("{:.1} GB written", bytes as f64 / 1e9));
            step.detail(programs.chain(seen.clone()).chain(written).collect::<Vec<_>>().join(", "));
        }
    })
}

/// How many bytes a process has written, without the programs it started. None when the system does not tell.
fn written_by(process: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{process}/io")).ok()?;
    text.lines().find_map(|line| line.strip_prefix("wchar: ")?.trim().parse().ok())
}

/// Reads the whole lines after `from`. Returns their length.
fn tell(news: &mut std::fs::File, from: u64, now: &mut BTreeMap<String, (String, Instant)>) -> std::io::Result<u64> {
    let mut bytes = Vec::new();
    news.seek(SeekFrom::Start(from))?;
    news.read_to_end(&mut bytes)?;
    let whole = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
    for line in String::from_utf8_lossy(&bytes[..whole]).lines() {
        match line.split_once('\t') {
            Some(("", text)) => say(text),
            Some((name, "")) => {
                now.remove(name);
            }
            Some((name, text)) => {
                let since = now.get(name).map_or_else(Instant::now, |(_, since)| *since);
                now.insert(name.to_string(), (text.to_string(), since));
            }
            None => say(line),
        }
    }
    Ok(whole as u64)
}
