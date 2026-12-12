//! The agent's screen on the Nanika server: its own last log lines, so that Nanika's Peek shows
//! the engine working.
//!
//! The loop pushes plain lines here while a task is being planned, answered or run. A
//! background thread sends them with `nika screen put` (the text on standard input) at most
//! once every `interval`, and once more when the task ends. Nothing here ever blocks the loop
//! or a run: the lines go into a small buffer, and only the thread talks to `nika`. A `nika`
//! that has no `screen` command turns the feature off after one log line.
//!
//! The screen takes [`Clean`] text and nothing else: a line pushed to it, and the picture sent
//! with `screen put`, have been through the cleaner, so what is on the screen cannot hold a value
//! the engine hides. What a failed `nika screen put` printed is cleaned whole and only then cut.

use nk_core::env::{Clean, clean};
use nk_core::{Fault, FaultKind, Outcome};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How many lines the screen keeps.
pub(crate) const SCREEN_LINES: usize = 40;

/// How long the end of a task waits for the last update to go out.
const FINAL_WAIT: Duration = Duration::from_secs(10);

/// Most of a failed `nika screen put`'s standard error that is read, in bytes. It is cleaned whole
/// and then cut to [`FAILURE_MAX`] characters.
const STDERR_READ_CAP: u64 = 64 * 1024;
/// How many characters of a failure's words are kept.
const FAILURE_MAX: usize = 4_000;
/// When the whole read cap was used, this many characters at the end are dropped too: the last of
/// them may be the start of a value whose end was not read.
const STDERR_GUARD: usize = 4 * 1024;

/// How to run `nika screen put`.
#[derive(Clone)]
pub(crate) struct Sender {
    pub program: PathBuf,
    pub server: Option<String>,
    pub token: Option<String>,
    pub timeout: Duration,
}

impl Sender {
    /// Sends `text` as the agent's screen.
    fn put(&self, text: &Clean) -> Outcome<()> {
        let mut command = Command::new(&self.program);
        command.args(["screen", "put"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        // The new names, and for this release the old two with the same values.
        if let Some(server) = &self.server {
            command.env("NIKA_SERVER", server).env("CREW_SERVER", server);
        }
        if let Some(token) = &self.token {
            command.env("NIKA_TOKEN", token).env("CREW_TOKEN", token);
        }
        let mut child = command.spawn().map_err(|e| Fault::io(clean(&format!("cannot start {}: {e}", self.program.display())).into_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // A program that exits before reading everything closes the pipe: its exit status
            // says what went wrong, so a broken pipe is not an error of its own.
            let _ = stdin.write_all(text.as_bytes());
        }
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() > self.timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Fault::new(FaultKind::Timeout, "nika screen put took too long"));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(Fault::io(format!("cannot wait for nika screen put: {e}"))),
            }
        };
        if status.success() {
            return Ok(());
        }
        let mut message = Clean::empty();
        if let Some(mut stderr) = child.stderr.take() {
            let mut bytes = Vec::new();
            let _ = stderr.by_ref().take(STDERR_READ_CAP).read_to_end(&mut bytes);
            message = failure_words(&bytes, bytes.len() as u64 >= STDERR_READ_CAP);
        }
        Err(Fault::io(if message.is_empty() { clean(&format!("nika screen put failed ({status})")).into_string() } else { message.into_string() }))
    }
}

/// What a failed program printed: cleaned whole, and only then cut (and, when more came than was
/// read, without the end that may be the start of a value).
fn failure_words(bytes: &[u8], more_came: bool) -> Clean {
    let whole = clean(String::from_utf8_lossy(bytes).trim());
    let room = if more_came { whole.chars().count().saturating_sub(STDERR_GUARD) } else { usize::MAX };
    whole.clip(room.min(FAILURE_MAX))
}

/// Whether the text `nika` printed says it has no `screen` command (an older `nika`).
pub(crate) fn lacks_screen(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("unknown command") || lower.contains("unknown screen") || lower.contains("unrecognized") || lower.contains("no such command")
}

/// The screen's text: the lines, one per line, oldest first.
pub(crate) fn screen_text(lines: &VecDeque<Clean>) -> Clean {
    let lines: Vec<Clean> = lines.iter().cloned().collect();
    clean(&format!("{}\n", Clean::join(&lines, "\n")))
}

/// How many of the loop's own lines are shown beside a run in motion.
const LOOP_LINES_BESIDE_A_RUN: usize = 8;

/// The line that stands before the loop's own lines while a run is in motion.
const BESIDE_THE_RUN: &str = "beside the run:";

impl State {
    /// Whether a run is in motion: the screen has a part for it.
    fn run_on(&self) -> bool {
        !self.runs.is_empty()
    }

    /// The lines to show. The queue (when the loop keeps more than one run in motion) comes first. Then one part, or
    /// while a run is in motion the run's last lines (with more than one run, each run's part, headed with its task, shares the
    /// room) and, only when the loop has said something since the run began, `beside the run:` and the loop's last lines, all
    /// within `SCREEN_LINES`.
    fn shown(&self) -> VecDeque<Clean> {
        let queue = self.queue.len().min(SCREEN_LINES);
        if !self.run_on() {
            if queue == 0 {
                return self.lines.clone();
            }
            let mut shown: VecDeque<Clean> = self.queue.iter().take(queue).cloned().collect();
            let room = SCREEN_LINES - queue;
            shown.extend(self.lines.iter().skip(self.lines.len().saturating_sub(room)).cloned());
            return shown;
        }
        let beside = if self.loop_lines.is_empty() { 0 } else { 1 + self.loop_lines.len() };
        let room = SCREEN_LINES.saturating_sub(beside + queue);
        let mut shown: VecDeque<Clean> = self.queue.iter().take(queue).cloned().collect();
        if let [(_, only)] = self.runs.as_slice() {
            shown.extend(only.iter().skip(only.len().saturating_sub(room)).cloned());
        } else {
            // Each run has the same share of the room, and a line of its own that says whose it is.
            let share = (room / self.runs.len()).max(2);
            for (task, lines) in &self.runs {
                shown.push_back(clean(&format!("run of {task}:")));
                let keep = share - 1;
                shown.extend(lines.iter().skip(lines.len().saturating_sub(keep)).cloned());
            }
        }
        if beside > 0 {
            shown.push_back(clean(BESIDE_THE_RUN));
            shown.extend(self.loop_lines.iter().cloned());
        }
        shown
    }
}

#[derive(Default)]
struct State {
    /// The lines when no run is in motion (one part): the loop's own and the run's together.
    lines: VecDeque<Clean>,
    /// While runs are in motion: each run's lines, in the order they began (the screen's first parts, one for each run: its
    /// task and its recorder's lines), and the lines the loop said since the first began (the last part, the last few of them).
    /// Both empty when no run is in motion.
    runs: Vec<(String, VecDeque<Clean>)>,
    loop_lines: VecDeque<Clean>,
    /// The loop's queue, one line each, at the top of the screen: the runs in motion, the approved plans that wait, the runs at
    /// rest and the plans that wait for a yes. Empty unless the loop keeps more than one run in motion (see `Server::show_queue`).
    queue: Vec<Clean>,
    /// How many things are being worked on (a run that goes on beside the loop, and the loop's own steps), so
    /// changes are sent while any is.
    active: u32,
    /// There are lines that Nanika has not been given.
    dirty: bool,
    last_sent: Option<Instant>,
    /// The end of a task asked for a last update.
    final_wanted: bool,
    /// Counts the last updates made, so a waiting end knows its own went out.
    finals_done: u64,
    stop: bool,
    /// This `nika` has no `screen` command, or the feature was never wanted.
    off: bool,
}

/// The screen: a buffer of lines and the rules for when they go out.
pub(crate) struct Screen {
    state: Mutex<State>,
    wake: Condvar,
    interval: Duration,
}

impl Screen {
    /// A screen that sends at most once every `interval`. With `None` it does nothing.
    pub(crate) fn new(interval: Option<Duration>) -> Self {
        let state = State { off: interval.is_none(), ..State::default() };
        Self { state: Mutex::new(state), wake: Condvar::new(), interval: interval.unwrap_or(Duration::from_secs(2)) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds a line. It goes out with the next update, if a task is being worked on. The line is
    /// cleaned text: nothing else can be put on the screen.
    pub(crate) fn push(&self, line: &Clean) {
        self.push_to(line, None);
    }

    /// Adds a line a task's recorder made. While a run is in motion the lines of that run's own task are kept apart
    /// from the loop's own lines (see [`Screen::run_begins`]); the lines of any other task's recorder (a stop finished
    /// beside the run) are the loop's. With no run in motion they all go where the loop's go.
    pub(crate) fn push_run(&self, task: &str, line: &Clean) {
        let own = self.lock().runs.iter().any(|(owner, _)| owner == task);
        self.push_to(line, own.then_some(task));
    }

    fn push_to(&self, line: &Clean, from_run: Option<&str>) {
        let mut state = self.lock();
        if state.off {
            return;
        }
        for part in line.lines().filter(|part| !part.trim().is_empty()) {
            // A piece of cleaned text, cleaned again as a line of its own.
            let part = clean(part);
            let run_at = from_run.and_then(|task| state.runs.iter().position(|(owner, _)| owner == task));
            let (target, cap) = match (state.run_on(), run_at) {
                (false, _) => (&mut state.lines, SCREEN_LINES),
                (true, Some(at)) => (&mut state.runs[at].1, SCREEN_LINES),
                (true, None) => (&mut state.loop_lines, LOOP_LINES_BESIDE_A_RUN),
            };
            if target.len() == cap {
                target.pop_front();
            }
            target.push_back(part);
        }
        state.dirty = true;
        drop(state);
        self.wake.notify_all();
    }

    /// A run goes on beside the loop: from now the run's lines and the loop's own are two parts. What was on the
    /// screen so far is the run's context and stays as the start of its part. A run that begins beside another has a part
    /// of its own, which begins empty.
    pub(crate) fn run_begins(&self, task: &str) {
        let mut state = self.lock();
        if state.runs.iter().any(|(owner, _)| owner == task) {
            return;
        }
        if state.runs.is_empty() {
            let context = std::mem::take(&mut state.lines);
            state.loop_lines.clear();
            state.runs.push((task.to_string(), context));
        } else {
            state.runs.push((task.to_string(), VecDeque::new()));
        }
    }

    /// The run of `task` is over. When it was the last one: one part again, the run's lines and then what the loop said
    /// meanwhile, nothing lost. When others go on, the last of its lines join the loop's.
    pub(crate) fn run_ends(&self, task: &str) {
        let mut state = self.lock();
        let Some(at) = state.runs.iter().position(|(owner, _)| owner == task) else { return };
        let (_, mut ended) = state.runs.remove(at);
        if state.runs.is_empty() {
            ended.extend(std::mem::take(&mut state.loop_lines));
            while ended.len() > SCREEN_LINES {
                ended.pop_front();
            }
            state.lines = ended;
        } else {
            state.loop_lines.extend(ended);
            while state.loop_lines.len() > LOOP_LINES_BESIDE_A_RUN {
                state.loop_lines.pop_front();
            }
        }
        state.dirty = true;
    }

    /// Sets the queue shown at the top of the screen. It is rewritten when its lines changed, and only then: nothing goes out
    /// because time passed.
    pub(crate) fn set_queue(&self, lines: Vec<Clean>) {
        let mut state = self.lock();
        if state.off || state.queue == lines {
            return;
        }
        state.queue = lines;
        state.dirty = true;
        // Nothing is at work (the last run just ended, or nothing runs and an approved plan waits): updates are sent only while
        // something is, so this one goes out by itself. Without it the screen kept saying a run was in motion for ever.
        if state.active == 0 {
            state.final_wanted = true;
        }
        drop(state);
        self.wake.notify_all();
    }

    /// A task starts: updates are sent from now on.
    pub(crate) fn begin(&self) {
        self.lock().active += 1;
        self.wake.notify_all();
    }

    /// A task ends: one more update goes out at once if there is anything new, and the call
    /// waits (a few seconds at most) for it. Updates stop until the next task.
    pub(crate) fn end(&self) {
        let mut state = self.lock();
        if state.active == 0 {
            return;
        }
        // Others are still at work: the last one to end sends the last update.
        if state.active > 1 {
            state.active -= 1;
            return;
        }
        if state.dirty && !state.off && !state.stop {
            let wanted = state.finals_done + 1;
            state.final_wanted = true;
            self.wake.notify_all();
            let deadline = Instant::now() + FINAL_WAIT;
            while state.finals_done < wanted && !state.off && !state.stop {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
                state = self.wake.wait_timeout(state, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        }
        state.active = 0;
    }

    /// Ends the sending thread after one last update.
    pub(crate) fn shutdown(&self) {
        let mut state = self.lock();
        state.stop = true;
        drop(state);
        self.wake.notify_all();
    }

    /// The thread's body: sends when an update is due, until [`Screen::shutdown`]. What it has to
    /// say about itself it says through `log`, as cleaned text.
    pub(crate) fn run(&self, sender: &Sender, log: &(dyn Fn(&Clean) + Send + Sync)) {
        let poll = (self.interval / 4).clamp(Duration::from_millis(5), Duration::from_millis(200));
        let mut failing = false;
        loop {
            let mut state = self.lock();
            let due = state.dirty && state.active > 0 && state.last_sent.is_none_or(|at| at.elapsed() >= self.interval);
            let last_call = state.stop;
            if state.off || (last_call && !state.dirty) {
                return;
            }
            if due || state.final_wanted || last_call {
                let text = screen_text(&state.shown());
                let was_final = state.final_wanted;
                state.dirty = false;
                state.final_wanted = false;
                state.last_sent = Some(Instant::now());
                drop(state);
                let result = sender.put(&text);
                let mut state = self.lock();
                match &result {
                    Ok(()) => {
                        if failing {
                            log(&clean("the agent's screen is being updated again"));
                            failing = false;
                        }
                    }
                    Err(fault) if lacks_screen(&fault.message) => {
                        log(&clean("this `nika` program has no `screen` command (it is too old), so the agent's screen is not updated"));
                        state.off = true;
                    }
                    Err(fault) => {
                        // Lines that did not go out are sent with the next update.
                        state.dirty = true;
                        if !failing {
                            log(&clean(&format!("could not update the agent's screen: {}", clean(&fault.message).first_line())));
                            failing = true;
                        }
                    }
                }
                if was_final {
                    state.finals_done += 1;
                }
                drop(state);
                self.wake.notify_all();
                if last_call {
                    return;
                }
                continue;
            }
            let _ = self.wake.wait_timeout(state, poll);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_is_the_lines_oldest_first_with_a_closing_newline() {
        let lines: VecDeque<Clean> = [clean("a"), clean("b")].into();
        assert_eq!(screen_text(&lines), "a\nb\n");
    }

    #[test]
    fn only_the_last_forty_lines_are_kept_and_blank_lines_are_dropped() {
        let screen = Screen::new(Some(Duration::from_secs(2)));
        for n in 0..50 {
            screen.push(&clean(&format!("line {n}")));
        }
        screen.push(&clean("\n  \nmulti\nline"));
        let state = screen.lock();
        assert_eq!(state.lines.len(), SCREEN_LINES);
        assert_eq!(state.lines.back().map(Clean::as_str), Some("line"));
        assert_eq!(state.lines.front().map(Clean::as_str), Some("line 12"));
    }

    #[test]
    fn a_screen_with_no_interval_keeps_nothing() {
        let screen = Screen::new(None);
        screen.push(&clean("hello"));
        assert!(screen.lock().lines.is_empty());
        screen.begin();
        screen.end();
    }

    #[test]
    fn a_screen_stays_active_until_every_one_who_began_has_ended() {
        // A run that goes on beside the loop keeps the screen active while the loop's own steps begin and end.
        let screen = Screen::new(Some(Duration::from_secs(2)));
        screen.begin();
        screen.begin();
        screen.end();
        assert!(screen.lock().active > 0, "the first has not ended");
        screen.end();
        assert_eq!(screen.lock().active, 0);
        screen.end();
        assert_eq!(screen.lock().active, 0, "an end with no begin changes nothing");
    }

    #[test]
    fn many_lines_of_the_loop_beside_a_run_do_not_push_the_runs_lines_off_the_screen() {
        let screen = Screen::new(Some(Duration::from_secs(2)));
        screen.push(&clean("running task_1"));
        screen.run_begins("task_1");
        for n in 0..20 {
            screen.push_run("task_1", &clean(&format!("run line {n}")));
        }
        for n in 0..100 {
            screen.push(&clean(&format!("loop line {n}")));
        }
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert!(shown.len() <= SCREEN_LINES, "{} lines", shown.len());
        // The run's lines are all still there, in order, then the one line that says what follows, then the loop's last 8.
        assert!(shown.contains(&"run line 0".to_string()) && shown.contains(&"run line 19".to_string()), "{shown:?}");
        let at = shown.iter().position(|line| line == "beside the run:").expect("the loop's part has its heading");
        assert_eq!(shown[at - 1], "run line 19");
        let loops: Vec<&String> = shown[at + 1..].iter().collect();
        assert_eq!(loops.len(), 8, "{loops:?}");
        assert_eq!(loops[0], "loop line 92");
        assert_eq!(loops[7], "loop line 99");
    }

    #[test]
    fn a_run_in_motion_with_nothing_said_by_the_loop_is_one_part_and_with_no_run_it_is_one_part_as_before() {
        let screen = Screen::new(Some(Duration::from_secs(2)));
        screen.push(&clean("before"));
        screen.run_begins("task_1");
        screen.push_run("task_1", &clean("run line"));
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert_eq!(shown, ["before", "run line"], "nothing from the loop since the run began: no second part");
        screen.push(&clean("a note of the loop"));
        screen.run_ends("task_1");
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert_eq!(shown, ["before", "run line", "a note of the loop"], "one part again, nothing lost");
        screen.push_run("task_1", &clean("a run line with no run in motion"));
        assert_eq!(screen.lock().shown().back().map(Clean::as_str), Some("a run line with no run in motion"), "with no run in motion both go to one part");
    }

    #[test]
    fn the_lines_of_a_recorder_of_another_task_beside_a_run_are_the_loops_not_the_runs() {
        // A stop finished on the loop's thread beside the run in motion reports through a recorder of its own.
        let screen = Screen::new(Some(Duration::from_secs(2)));
        screen.run_begins("task_1");
        screen.push_run("task_1", &clean("the run's own line"));
        screen.push_run("task_2", &clean("task_2 cancelled"));
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert_eq!(shown, ["the run's own line", "beside the run:", "task_2 cancelled"], "{shown:?}");
    }

    #[test]
    fn runs_in_motion_two_runs_have_a_part_each_with_a_heading_the_queue_comes_first_and_one_ending_leaves_the_other() {
        let screen = Screen::new(Some(Duration::from_secs(2)));
        screen.run_begins("task_1");
        screen.run_begins("task_2");
        screen.push_run("task_1", &clean("one works"));
        screen.push_run("task_2", &clean("two works"));
        screen.push(&clean("the loop says"));
        screen.set_queue(vec![clean("In motion, 2 of 2: A"), clean("In motion, 2 of 2: B")]);
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert_eq!(
            shown,
            ["In motion, 2 of 2: A", "In motion, 2 of 2: B", "run of task_1:", "one works", "run of task_2:", "two works", "beside the run:", "the loop says"],
            "{shown:?}"
        );
        assert!(shown.len() <= SCREEN_LINES);
        // The first run ends: the second keeps its part, and the last of the first's lines go with the loop's.
        screen.run_ends("task_1");
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert_eq!(shown, ["In motion, 2 of 2: A", "In motion, 2 of 2: B", "two works", "beside the run:", "the loop says", "one works"], "{shown:?}");
    }

    #[test]
    fn runs_in_motion_the_queue_is_rewritten_when_it_changes_and_never_because_time_passed() {
        let screen = Screen::new(Some(Duration::from_secs(2)));
        screen.set_queue(vec![clean("Waiting for a yes: A")]);
        assert!(screen.lock().dirty, "a queue that was not there is news");
        screen.lock().dirty = false;
        screen.set_queue(vec![clean("Waiting for a yes: A")]);
        assert!(!screen.lock().dirty, "the same queue is not sent again");
        screen.set_queue(vec![clean("Waiting for a yes: A"), clean("Waiting for a yes: B")]);
        assert!(screen.lock().dirty, "a changed queue is");
        // With no run in motion the queue still heads the screen, and the loop's lines follow it.
        screen.push(&clean("a line"));
        let shown: Vec<String> = screen.lock().shown().iter().map(|line| line.to_string()).collect();
        assert_eq!(shown, ["Waiting for a yes: A", "Waiting for a yes: B", "a line"]);
        // A screen that is off keeps no queue.
        let off = Screen::new(None);
        off.set_queue(vec![clean("x")]);
        assert!(off.lock().queue.is_empty());
    }

    #[test]
    fn runs_in_motion_a_queue_that_changes_while_nothing_is_at_work_is_sent_by_itself_and_one_that_changes_during_work_waits_for_the_work() {
        let screen = Screen::new(Some(Duration::from_secs(2)));
        // The last run ended: the queue that still said it was in motion is rewritten, with no task begun to send it.
        screen.set_queue(vec![clean("In motion, 1 of 2: X")]);
        screen.lock().final_wanted = false;
        screen.set_queue(Vec::new());
        assert!(screen.lock().final_wanted, "nothing is at work, so nothing else would send the change");
        // While a task is at work its own update sends it.
        screen.begin();
        screen.lock().final_wanted = false;
        screen.set_queue(vec![clean("Waiting for a yes: A")]);
        assert!(!screen.lock().final_wanted, "a task at work sends it with its next update");
        assert!(screen.lock().dirty);
    }

    #[test]
    fn an_old_nika_is_told_from_its_words() {
        assert!(lacks_screen("crew: unknown command \"screen\""));
        assert!(lacks_screen("error: unrecognized subcommand 'screen'"));
        assert!(!lacks_screen("connection refused"));
    }

    #[test]
    fn what_a_failed_screen_put_printed_is_cleaned_whole_and_then_cut() {
        // A password that starts just before the cut of what is kept: cut first, "hunte" is left.
        let mut text = "x".repeat(FAILURE_MAX - 20);
        text.push_str(" https://u:hunter2@host.example/x.git and then some more words after the address");
        let kept = failure_words(text.as_bytes(), false);
        assert!(!kept.contains("hunte"), "{kept}");
        assert!(kept.chars().count() <= FAILURE_MAX);
        // More came than was read: the end of what was read may be the start of a value.
        let mut long = "y".repeat(STDERR_READ_CAP as usize - 12);
        long.push_str(" https://u:hunt");
        let kept = failure_words(long.as_bytes(), true);
        assert!(!kept.contains("hunt") && !kept.contains("https://u:"), "the unfinished end is dropped");
        assert_eq!(failure_words(b"  plain words \n", false), "plain words");
    }
}
