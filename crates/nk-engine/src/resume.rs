//! Rebuilding the state of an interrupted run from the events it wrote before it died.
//!
//! `restore` is a pure fold over the log. It says which phases are finished and must not
//! run again, which were started but never finished, what was said and decided so far, what
//! the checks showed before the work began, and how much the run has already cost.

use crate::ask::{ACCEPT_WITHOUT, Asked, TRY_AGAIN, check_in_title, kind_of, runtime_of_answer};
use crate::prompt::BaselineCheck;
use crate::run::{Tally, accepted_text, pass_text, upsert_text};
use nk_core::{
    Event, EventKind, FailReason, Fault, HumanAsk, MissionSpec, Outcome, PhaseId, PhaseKind, PhaseOutcome, RunId, Runtime,
    Tier, Workspace,
};
use std::collections::{HashMap, HashSet};

/// A phase that was started but never finished.
#[derive(Debug, Default)]
pub(crate) struct PhaseResume {
    /// A question this phase asked a person that was never answered.
    pub ask: Option<HumanAsk>,
    /// The tier of the last attempt started since the phase (re)started.
    pub last_tier: Option<Tier>,
    /// The highest attempt number seen for the phase before the interruption.
    pub last_attempt: Option<u32>,
    /// For an interrupted rework of a work phase: the blockers it was sent back for.
    pub blockers: Vec<String>,
    /// For an interrupted review: the blockers of its last readable verdict.
    pub review_blockers: Vec<String>,
    /// The run rested, it was not cut off half way ([`rested_log`]): the log ends with a rest note ([`crate::REST_NOTE`] or
    /// [`crate::REST_ASKED_NOTE`]) or with a question nobody answered. Nothing of this phase was in progress: the step that was
    /// about to start had not, or the attempt and its checks were over before the question.
    pub rested: bool,
    /// The final message of the last attempt that finished (what a judged attempt said, for judging it again).
    pub final_text: String,
    /// For a review: how many times it sent its targets back for rework (the rounds it has used). Counted as the rounds
    /// of the live run are: one for each verdict with blockers that was followed by the start of a rework of one of its
    /// targets. A review that is carried on starts with this many rounds used.
    pub rounds: u32,
    /// For a review inside a round that a rest or a crash cut short (a rework of one of its targets began after its last
    /// verdict with blockers): the targets not sent back in that round yet, in order. The live run would have sent them
    /// back, with the same blockers and the same round, before the reviewer ran again.
    pub unsent: Vec<PhaseId>,
    /// For a rework: the round of the review that sent it back (1 for the first). The first round starts on the tier
    /// the work last passed on, a later one a tier above it.
    pub rework_round: u32,
    /// Attempts started since the phase started, or since the last answer that let it go on (`try again`,
    /// `keep going`): what the attempt budget counts. A run that rested carries on with these used.
    pub used: u32,
    /// The last attempt could not start and a person said to go on (`try again`, or a switch of runtime): it was no failure of
    /// the work, so the next attempt is on the same tier.
    pub no_climb: bool,
    /// For a review: the blockers that were sent back in the last round that began (the blockers of the verdict before the
    /// rework of its target started), which the next review judges the fix against. Empty before a first send-back.
    pub sent_back: Vec<String>,
    /// For a review: the commit the workspace was at when that last round's fix began (`git diff` of it shows the fix alone).
    pub fix_base: Option<String>,
    /// For a review: the warnings of its first verdict (the last verdict that is not of a review of a fix), which a review of
    /// a fix is shown beside the findings on record.
    pub warnings: Vec<String>,
}

impl PhaseResume {
    /// Whether the next attempt is one tier above the last: an attempt had failed, and not because its worker could not start.
    pub(crate) fn climbs(&self) -> bool {
        self.last_tier.is_some() && !self.no_climb
    }
}

/// Everything a resumed run needs to carry on.
pub(crate) struct Restored {
    pub spec: MissionSpec,
    pub run: RunId,
    /// `None` when the run died before its workspace was ready.
    pub workspace: Option<Workspace>,
    /// Time of the first and last event already written.
    pub first_at: u64,
    pub last_at: u64,
    /// Attempts and cost of the whole run so far.
    pub tally: Tally,
    pub passed: HashSet<PhaseId>,
    /// Phases that finished (passed, failed or skipped) and are not run again.
    pub done: HashSet<PhaseId>,
    pub texts: Vec<(PhaseId, String)>,
    pub last_tier: HashMap<PhaseId, Tier>,
    pub attempt_numbers: HashMap<PhaseId, u32>,
    /// The highest `ask-N` number used, so new questions get fresh ids.
    pub asks: u32,
    pub first_failure: Option<(PhaseId, FailReason)>,
    pub open: HashMap<PhaseId, PhaseResume>,
    /// For each work phase, the results of its baseline checks already in the log, in the order
    /// the checks ran. Fewer than the phase has checks when the baseline was cut short.
    pub baselines: HashMap<PhaseId, Vec<BaselineCheck>>,
    /// The commit the workspace was at after the last change in the log (the base when there is
    /// none, and empty when the log has no `WorkspaceReady`).
    pub head: String,
    /// The commit the workspace was at when each started phase first started: the commit of the
    /// last recorded change before its first `PhaseStarted`, else the base.
    pub phase_bases: HashMap<PhaseId, String>,
    /// How many times a person answered `keep going` to a question about the budget: each raised the limit
    /// by the policy's amount, and the raise stands after a resume.
    pub budget_raises: u32,
    /// The checks a person agreed to do without, from the log: the phase, the check and who agreed. A run that is
    /// carried on keeps them set aside.
    pub set_aside: Vec<(PhaseId, String, String)>,
    /// The runtime a person moved the rest of the run to, from the log (the last such answer).
    pub runtime_switch: Option<Runtime>,
    /// The open findings on record in the run, in the run's work and in code it did not change, in order, each text once,
    /// and the reviews that recorded one in the work.
    pub open_work: Vec<String>,
    pub open_elsewhere: Vec<String>,
    pub open_reviews: Vec<PhaseId>,
}

/// What is known about one phase while folding.
#[derive(Default)]
struct Track {
    open: bool,
    started: u32,
    last_tier: Option<Tier>,
    last_attempt: Option<u32>,
    since: u32,
    final_text: String,
    review: Option<(Vec<String>, Vec<String>)>,
    blockers: Vec<String>,
    rework_round: u32,
    no_climb: bool,
}

/// Whether a log ends with a rest note (either of [`crate::REST_NOTE`] and [`crate::REST_ASKED_NOTE`]): the words and the level of
/// the note a carried-on run writes first come from this, not from [`rested_log`].
pub(crate) fn ends_with_a_rest_note(events: &[Event]) -> bool {
    events.last().is_some_and(|event| matches!(&event.kind, EventKind::Note { message, .. } if message == crate::REST_NOTE || message == crate::REST_ASKED_NOTE))
}

/// Whether a log is the log of a run that rested, as against one that was cut off. It ends with a rest note (either of
/// [`crate::REST_NOTE`] and [`crate::REST_ASKED_NOTE`]), or with a question that nobody answered: a kill between the gate's put
/// of a question and the engine's rest note leaves exactly that. Nothing else was in progress at that moment: the attempt and
/// its checks were over and the workspace was put back before the question was asked.
pub(crate) fn rested_log(events: &[Event]) -> bool {
    events.last().is_some_and(|event| match &event.kind {
        EventKind::Note { message, .. } => message == crate::REST_NOTE || message == crate::REST_ASKED_NOTE,
        EventKind::HumanAsked { .. } => true,
        _ => false,
    })
}

/// Folds a run's events into the state to resume from. `Fault::invalid` when there is no
/// `RunStarted` (nothing to resume) or the run already has `RunFinished`. `default_attempts` is the attempts a work phase
/// gets when it does not say (the policy's), which the answers that cap the attempts used need.
pub(crate) fn restore(events: &[Event], default_attempts: u32) -> Outcome<Restored> {
    let mut spec: Option<MissionSpec> = None;
    let mut run: Option<RunId> = None;
    let mut workspace = None;
    let mut finished = false;
    let mut tracks: HashMap<PhaseId, Track> = HashMap::new();
    let (mut passed, mut failed, mut skipped) = (HashSet::new(), HashSet::new(), HashSet::new());
    let mut texts: Vec<(PhaseId, String)> = Vec::new();
    let mut last_tier = HashMap::new();
    let mut attempt_numbers: HashMap<PhaseId, u32> = HashMap::new();
    let mut asks = 0u32;
    let mut first_failure: Option<(PhaseId, FailReason)> = None;
    let mut tally = Tally::default();
    let mut open_attempts: HashSet<(PhaseId, u32)> = HashSet::new();
    let mut pending: Option<(PhaseId, HumanAsk)> = None;
    let mut last_blockers: Vec<String> = Vec::new();
    let mut baselines: HashMap<PhaseId, Vec<BaselineCheck>> = HashMap::new();
    // Where the workspace is as the log is read: the base, then the commit of each recorded change.
    let mut head = String::new();
    let mut phase_bases: HashMap<PhaseId, String> = HashMap::new();
    let mut budget_raises = 0u32;
    let mut set_aside: Vec<(PhaseId, String, String)> = Vec::new();
    let mut runtime_switch: Option<Runtime> = None;
    // The rounds each review has used, and the reviews whose last verdict had blockers that no rework has begun for yet.
    let mut rounds: HashMap<PhaseId, u32> = HashMap::new();
    let mut armed: HashSet<PhaseId> = HashSet::new();
    // The reviews that are inside a round (a rework of one of their targets began after the verdict), and the targets each
    // has sent back in it so far.
    let mut in_round: HashSet<PhaseId> = HashSet::new();
    let mut sent: HashMap<PhaseId, Vec<PhaseId>> = HashMap::new();
    // What each review last sent back, and where the workspace was when that fix began; what each review's last verdict
    // blocked on; and the open findings on record.
    let mut sent_back: HashMap<PhaseId, Vec<String>> = HashMap::new();
    let mut fix_bases: HashMap<PhaseId, String> = HashMap::new();
    let mut verdict_blockers: HashMap<PhaseId, Vec<String>> = HashMap::new();
    let mut first_warnings: HashMap<PhaseId, Vec<String>> = HashMap::new();
    let (mut open_work, mut open_elsewhere, mut open_reviews): (Vec<String>, Vec<String>, Vec<PhaseId>) = (Vec::new(), Vec::new(), Vec::new());

    for event in events {
        let phase = event.phase.as_ref();
        match &event.kind {
            EventKind::RunStarted { spec: s, .. } => {
                spec = Some(s.clone());
                run = Some(event.run.clone());
            }
            EventKind::RunFinished { .. } => finished = true,
            EventKind::WorkspaceReady { path, branch, base_commit } => {
                workspace =
                    Some(Workspace { path: path.clone(), branch: branch.clone(), base_commit: base_commit.clone() });
                head = base_commit.clone();
            }
            EventKind::ChangeRecorded { commit, .. } => head = commit.clone(),
            EventKind::PhaseStarted { .. } => {
                if let Some(id) = phase {
                    // The first start of a phase fixes its base; a rework starts it again, from where it is.
                    phase_bases.entry(id.clone()).or_insert_with(|| head.clone());
                    let t = tracks.entry(id.clone()).or_default();
                    // A second start of the same phase is a rework after review blockers.
                    t.blockers = if t.started > 0 { last_blockers.clone() } else { Vec::new() };
                    t.started += 1;
                    t.since = 0;
                    t.open = true;
                    t.last_tier = None;
                    t.review = None;
                    t.rework_round = 0;
                    // A rework of one of a review's targets, after a verdict with blockers: that is a round of the review.
                    // Every target that is sent back in a round gets that round, not only the first.
                    if let Some(s) = &spec {
                        for review in s.phases.iter().filter(|p| p.kind == PhaseKind::Review && p.depends.contains(id)) {
                            if armed.remove(&review.id) {
                                *rounds.entry(review.id.clone()).or_insert(0) += 1;
                                in_round.insert(review.id.clone());
                                // The fix begins here: the blockers it was sent back for and the commit it starts from.
                                fix_bases.insert(review.id.clone(), head.clone());
                                sent_back.insert(review.id.clone(), verdict_blockers.get(&review.id).cloned().unwrap_or_default());
                            }
                            let already = sent.entry(review.id.clone()).or_default();
                            if in_round.contains(&review.id) && !already.contains(id) {
                                already.push(id.clone());
                                t.rework_round = rounds.get(&review.id).copied().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            EventKind::PhaseFinished { outcome } => {
                let Some(id) = phase else { continue };
                let kind = spec.as_ref().and_then(|s| s.phases.iter().find(|p| &p.id == id)).map(|p| p.kind);
                let t = tracks.entry(id.clone()).or_default();
                match outcome {
                    PhaseOutcome::Passed => {
                        t.open = false;
                        failed.remove(id);
                        passed.insert(id.clone());
                        let text = match (kind, &t.review) {
                            (Some(PhaseKind::Review), Some((blockers, _))) if !blockers.is_empty() => {
                                accepted_text(blockers)
                            }
                            (Some(PhaseKind::Review), Some((_, warnings))) => pass_text(warnings),
                            (Some(PhaseKind::Review), None) => pass_text(&[]),
                            _ => t.final_text.clone(),
                        };
                        upsert_text(&mut texts, id, text);
                        if kind != Some(PhaseKind::Review)
                            && let Some(tier) = t.last_tier
                        {
                            last_tier.insert(id.clone(), tier);
                        }
                    }
                    // A cancelled phase was interrupted by whoever cancelled; run it again.
                    PhaseOutcome::Failed { why: FailReason::Cancelled } => {
                        t.open = true;
                        passed.remove(id);
                    }
                    PhaseOutcome::Failed { why } => {
                        t.open = false;
                        passed.remove(id);
                        failed.insert(id.clone());
                        if first_failure.is_none() {
                            first_failure = Some((id.clone(), why.clone()));
                        }
                    }
                }
            }
            EventKind::PhaseSkipped { .. } => {
                if let Some(id) = phase {
                    skipped.insert(id.clone());
                }
            }
            EventKind::AttemptStarted { tier, .. } => {
                if let (Some(id), Some(n)) = (phase, event.attempt) {
                    tally.attempts += 1;
                    open_attempts.insert((id.clone(), n));
                    let highest = attempt_numbers.entry(id.clone()).or_insert(0);
                    *highest = (*highest).max(n);
                    let t = tracks.entry(id.clone()).or_default();
                    t.last_tier = Some(*tier);
                    t.last_attempt = Some(n);
                    t.since += 1;
                    t.no_climb = false;
                }
            }
            EventKind::AttemptFinished { result } => {
                if let (Some(id), Some(n)) = (phase, event.attempt) {
                    open_attempts.remove(&(id.clone(), n));
                    tracks.entry(id.clone()).or_default().final_text = result.final_text.clone();
                }
                match result.usage.cost_usd {
                    Some(cost) => tally.total += cost,
                    None => tally.missing = true,
                }
            }
            EventKind::BaselineFinished { check, passed, output_tail, .. } => {
                if let Some(id) = phase {
                    let result = BaselineCheck { name: check.clone(), passed: *passed, output_tail: output_tail.clone() };
                    baselines.entry(id.clone()).or_default().push(result);
                }
            }
            EventKind::ReviewFinished { blockers, warnings, earlier, open_in_work, open_elsewhere: elsewhere, .. } => {
                if let (Some(id), true) = (phase, earlier.is_empty()) {
                    first_warnings.insert(id.clone(), warnings.clone());
                }
                for finding in open_in_work {
                    if !open_work.contains(finding) && !open_elsewhere.contains(finding) {
                        open_work.push(finding.clone());
                        if let Some(id) = phase.filter(|id| !open_reviews.contains(id)) {
                            open_reviews.push(id.clone());
                        }
                    }
                }
                for finding in elsewhere {
                    if !open_work.contains(finding) && !open_elsewhere.contains(finding) {
                        open_elsewhere.push(finding.clone());
                    }
                }
                if let Some(id) = phase {
                    verdict_blockers.insert(id.clone(), blockers.clone());
                    tracks.entry(id.clone()).or_default().review = Some((blockers.clone(), warnings.clone()));
                    // A verdict ends the round that was going on.
                    in_round.remove(id);
                    sent.remove(id);
                    if blockers.is_empty() {
                        armed.remove(id);
                    } else {
                        armed.insert(id.clone());
                    }
                }
                last_blockers = blockers.clone();
            }
            EventKind::HumanAsked { ask } => {
                if let Some(n) = ask.ask_id.strip_prefix("ask-").and_then(|n| n.parse::<u32>().ok()) {
                    asks = asks.max(n);
                }
                if let Some(id) = phase {
                    pending = Some((id.clone(), ask.clone()));
                }
            }
            EventKind::HumanAnswered { answer }
                if pending.as_ref().is_some_and(|(_, ask)| ask.ask_id == answer.ask_id) =>
            {
                // What the answer gives, counted the way the live run counts it (`run_work`, `settle_repeat`):
                // `keep going` on the budget raises the limit and changes nothing else; `try again` on "out of attempts" gives
                // a fresh allowance; `try again` on "failed the same way twice" and on the with-or-without question keeps
                // what was used and leaves room for one more attempt (`min(used, budget - 1)`); `accept without it` sets the
                // check aside and changes nothing else. An answer to a question the engine does not know that lets the run
                // go on gives a fresh allowance, as it always did.
                if let Some((id, ask)) = &pending {
                    let said = answer.answer.trim();
                    let said_is = |word: &str| said.eq_ignore_ascii_case(word);
                    let first = ask.options.first().is_some_and(|go_on| said_is(go_on));
                    let budget = spec
                        .as_ref()
                        .and_then(|s| s.phases.iter().find(|p| &p.id == id))
                        .and_then(|p| p.max_attempts)
                        .unwrap_or(default_attempts)
                        .max(1);
                    let track = tracks.entry(id.clone()).or_default();
                    match kind_of(ask) {
                        Asked::Budget if first => budget_raises += 1,
                        Asked::OutOfAttempts if first => track.since = 0,
                        Asked::SameTwice if first => track.since = track.since.min(budget - 1),
                        Asked::SameAsBefore if said_is(ACCEPT_WITHOUT) => {
                            let check = check_in_title(&ask.title).unwrap_or_default().to_string();
                            if !set_aside.iter().any(|(phase, name, _)| phase == id && *name == check) {
                                set_aside.push((id.clone(), check, answer.by.clone()));
                            }
                        }
                        Asked::SameAsBefore if said_is(TRY_AGAIN) => track.since = track.since.min(budget - 1),
                        // A worker that could not start: the attempt is given back and the next one is on the same tier;
                        // a switch of runtime stands for the rest of the run.
                        Asked::NotStarted if said_is(TRY_AGAIN) || runtime_of_answer(said).is_some() => {
                            track.since = track.since.saturating_sub(1);
                            track.no_climb = true;
                            if let Some(to) = runtime_of_answer(said) {
                                runtime_switch = Some(to);
                            }
                        }
                        Asked::Other if first => track.since = 0,
                        _ => {}
                    }
                }
                pending = None;
            }
            _ => {}
        }
    }

    let run = run.ok_or_else(|| Fault::invalid("these events have no RunStarted, so there is no run to resume"))?;
    let spec = spec.ok_or_else(|| Fault::invalid("these events have no mission to resume"))?;
    if finished {
        return Err(Fault::invalid(format!("run {run} already finished and cannot be resumed")));
    }
    // An attempt that never finished has no known cost.
    if !open_attempts.is_empty() {
        tally.missing = true;
    }

    // A log that ends with a rest note, or with a question nobody answered: the run rested, it was not cut off.
    let rested = rested_log(events);
    let mut open = HashMap::new();
    for (id, t) in tracks {
        if !t.open {
            continue;
        }
        let ask = pending.as_ref().filter(|(phase, _)| *phase == id).map(|(_, ask)| ask.clone());
        let resume = PhaseResume {
            ask,
            last_tier: t.last_tier,
            last_attempt: t.last_attempt,
            blockers: t.blockers,
            review_blockers: t.review.map(|(blockers, _)| blockers).unwrap_or_default(),
            rested,
            rounds: rounds.get(&id).copied().unwrap_or(0),
            // A round that was begun and not finished: the targets of the review that were not sent back in it, in order.
            unsent: if in_round.contains(&id) {
                let done = sent.get(&id).cloned().unwrap_or_default();
                spec.phases
                    .iter()
                    .find(|p| p.id == id)
                    .map(|review| spec.phases.iter().filter(|p| p.kind == PhaseKind::Work && review.depends.contains(&p.id) && !done.contains(&p.id)).map(|p| p.id.clone()).collect())
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
            rework_round: t.rework_round,
            final_text: t.final_text,
            used: t.since,
            no_climb: t.no_climb,
            sent_back: sent_back.get(&id).cloned().unwrap_or_default(),
            fix_base: fix_bases.get(&id).cloned(),
            warnings: first_warnings.get(&id).cloned().unwrap_or_default(),
        };
        open.insert(id, resume);
    }
    passed.retain(|id| !open.contains_key(id));
    let done: HashSet<PhaseId> =
        passed.iter().chain(&failed).chain(&skipped).filter(|id| !open.contains_key(*id)).cloned().collect();
    let first_at = events.first().map_or(0, |e| e.at_ms);
    let last_at = events.last().map_or(0, |e| e.at_ms);
    Ok(Restored {
        spec,
        run,
        workspace,
        first_at,
        last_at,
        tally,
        passed,
        done,
        texts,
        last_tier,
        attempt_numbers,
        asks,
        first_failure,
        open,
        baselines,
        head,
        phase_bases,
        budget_raises,
        set_aside,
        runtime_switch,
        open_work,
        open_elsewhere,
        open_reviews,
    })
}
