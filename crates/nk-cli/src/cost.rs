//! The cost switches of `nk run`, `nk resume`, `nk eval run` and `nk serve`: five settings for the
//! techniques meant to spend fewer tokens, all off (or at the number they always were) by default.
//!
//! | Flag | Variable | `serve.json` key | Values | Default |
//! |---|---|---|---|---|
//! | `--terse` | `NK_TERSE` | `terse` | on, off | off |
//! | `--lean-code` | `NK_LEAN_CODE` | `lean_code` | on, off | off |
//! | `--effort` | `NK_EFFORT` | `effort` | default, low, medium, high | default |
//! | `--review-effort` | `NK_REVIEW_EFFORT` | `review_effort` | default, low, medium, high | default |
//! | `--carry-chars` | `NK_CARRY_CHARS` | `carry_chars` | a number from 200 to 20000 | 1500 |
//! | `--resume-retry` | `NK_RESUME_RETRY` | `resume_retry` | on, off | off |
//!
//! `--effort` is the reasoning effort of the WRITERS (a work phase, a fix round); `--review-effort` is the reviewers'.
//! `--effort low` alone leaves every reviewer at the program's default.
//!
//! Each is settled once, the way the sandbox is: the flag, else the variable, else (for `nk serve`) the key in
//! the settings file, else the default. A value that is not one of the allowed ones is refused before anything
//! starts, in one sentence that names the allowed ones and where the value came from. The settings reach
//! `nk-engine` (the prompt, the retry) as [`nk_engine::CostSwitches`] and `nk-worker` (the program's arguments) as
//! `WorkerConfig::claude_effort`, and a report written by `nk eval run` records them.

use crate::sandbox::parse_mode;
use nk_core::Fault;
use nk_engine::{CostSwitches, DEFAULT_CARRY_CHARS, MAX_CARRY_CHARS, MIN_CARRY_CHARS};
use nk_worker::{Effort, WorkerConfig};

/// What was given for each switch in one place (the command line, or the settings file). Nothing given is `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CostFlags {
    /// `--terse on|off`.
    pub terse: Option<bool>,
    /// `--lean-code on|off`.
    pub lean_code: Option<bool>,
    /// `--effort default|low|medium|high`; `Some(None)` is `default` said out loud, which beats a lower layer.
    pub effort: Option<Option<Effort>>,
    /// `--review-effort default|low|medium|high`, the reviewers'; `Some(None)` is `default` said out loud.
    pub review_effort: Option<Option<Effort>>,
    /// `--carry-chars N`.
    pub carry_chars: Option<usize>,
    /// `--resume-retry on|off`.
    pub resume_retry: Option<bool>,
}

/// The switches in effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CostSettings {
    pub terse: bool,
    pub lean_code: bool,
    /// `None` is `default`: the program chooses.
    pub effort: Option<Effort>,
    /// The reviewers' effort; `None` is `default`.
    pub review_effort: Option<Effort>,
    pub carry_chars: usize,
    pub resume_retry: bool,
}

impl Default for CostSettings {
    fn default() -> Self {
        Self { terse: false, lean_code: false, effort: None, review_effort: None, carry_chars: DEFAULT_CARRY_CHARS, resume_retry: false }
    }
}

/// Reads a number of characters from 200 to 20000.
pub(crate) fn parse_carry_chars(text: &str) -> Result<usize, String> {
    let shown = text.trim();
    match shown.parse::<usize>() {
        Ok(n) if (MIN_CARRY_CHARS..=MAX_CARRY_CHARS).contains(&n) => Ok(n),
        _ => Err(format!("must be a number from {MIN_CARRY_CHARS} to {MAX_CARRY_CHARS}, not `{shown}`")),
    }
}

/// `value` when it is given, else the variable `name` read by `parse` (a problem names the variable), else `file`, else `default`.
fn pick<T>(
    flag: Option<T>,
    name: &str,
    env: &dyn Fn(&str) -> Option<String>,
    parse: impl Fn(&str) -> Result<T, String>,
    file: Option<T>,
    default: T,
) -> Result<T, Fault> {
    if let Some(value) = flag {
        return Ok(value);
    }
    if let Some(text) = env(name).filter(|v| !v.trim().is_empty()) {
        return parse(&text).map_err(|why| Fault::invalid(format!("{name}: {why}")));
    }
    Ok(file.unwrap_or(default))
}

impl CostFlags {
    /// Settles every switch: what was given here wins, then the variables, then `file` (the `nk serve` settings
    /// file), then the default. A flag replaces its variable as a whole. A variable that is not one of the
    /// allowed values is a `Fault::invalid` that names it, unless a flag already decided that switch.
    pub(crate) fn resolve(&self, file: &CostFlags, env: &dyn Fn(&str) -> Option<String>) -> Result<CostSettings, Fault> {
        let default = CostSettings::default();
        Ok(CostSettings {
            terse: pick(self.terse, "NK_TERSE", env, parse_mode, file.terse, default.terse)?,
            lean_code: pick(self.lean_code, "NK_LEAN_CODE", env, parse_mode, file.lean_code, default.lean_code)?,
            effort: pick(self.effort, "NK_EFFORT", env, Effort::parse, file.effort, default.effort)?,
            review_effort: pick(self.review_effort, "NK_REVIEW_EFFORT", env, Effort::parse, file.review_effort, default.review_effort)?,
            carry_chars: pick(self.carry_chars, "NK_CARRY_CHARS", env, parse_carry_chars, file.carry_chars, default.carry_chars)?,
            resume_retry: pick(self.resume_retry, "NK_RESUME_RETRY", env, parse_mode, file.resume_retry, default.resume_retry)?,
        })
    }

    /// These with the gaps filled from `lower`.
    pub(crate) fn over(&self, lower: &CostFlags) -> CostFlags {
        CostFlags {
            terse: self.terse.or(lower.terse),
            lean_code: self.lean_code.or(lower.lean_code),
            effort: self.effort.or(lower.effort),
            review_effort: self.review_effort.or(lower.review_effort),
            carry_chars: self.carry_chars.or(lower.carry_chars),
            resume_retry: self.resume_retry.or(lower.resume_retry),
        }
    }
}

impl CostSettings {
    /// What the engine needs: the prompt rules, the cut, the retry.
    pub(crate) fn switches(&self) -> CostSwitches {
        CostSwitches {
            terse: self.terse,
            lean_code: self.lean_code,
            carry_chars: self.carry_chars,
            resume_retry: self.resume_retry,
            effort: self.effort.map_or("default", Effort::as_str),
            review_effort: self.review_effort.map_or("default", Effort::as_str),
        }
    }

    /// All six as one line, `terse off, lean-code off, effort default, carry-chars 1500, resume-retry off, review-effort default`.
    pub(crate) fn words(&self) -> String {
        let word = |on: bool| if on { "on" } else { "off" };
        format!(
            "terse {}, lean-code {}, effort {}, carry-chars {}, resume-retry {}, review-effort {}",
            word(self.terse),
            word(self.lean_code),
            self.effort.map_or("default", Effort::as_str),
            self.carry_chars,
            word(self.resume_retry),
            self.review_effort.map_or("default", Effort::as_str)
        )
    }

    /// Puts the reasoning effort of the WRITERS into the configuration of the worker that runs a mission's work phases.
    pub(crate) fn apply(&self, config: &mut WorkerConfig) {
        config.claude_effort = self.effort;
    }

    /// The configuration of the worker that runs a mission's REVIEW phases: `writers`' (as it is after [`Self::apply`]),
    /// with the reviewers' effort in place of the writers'. So `--effort low` alone leaves a reviewer at the default.
    pub(crate) fn for_reviewers(&self, writers: &WorkerConfig) -> WorkerConfig {
        writers.for_reviewers(self.review_effort)
    }

    /// Whether every switch is at its default, which is a run exactly as it was before the switches existed.
    pub(crate) fn is_default(&self) -> bool {
        *self == CostSettings::default()
    }

    /// The settings as an eval report records them: each as the word its flag takes.
    pub(crate) fn as_recorded(&self) -> nk_eval::Switches {
        let word = |on: bool| if on { "on" } else { "off" }.to_string();
        nk_eval::Switches {
            terse: word(self.terse),
            lean_code: word(self.lean_code),
            effort: self.effort.map_or("default", Effort::as_str).to_string(),
            review_effort: self.review_effort.map_or("default", Effort::as_str).to_string(),
            carry_chars: self.carry_chars.to_string(),
            resume_retry: word(self.resume_retry),
        }
    }

    /// What the line `nk run` prints about the run adds: the switches that are not at their default, or nothing.
    pub(crate) fn line_suffix(&self) -> String {
        if self.is_default() {
            return String::new();
        }
        let default = CostSettings::default();
        let mut parts: Vec<String> = Vec::new();
        let mut on = |name: &str, now: bool, was: bool| {
            if now != was {
                parts.push(format!("{name} {}", if now { "on" } else { "off" }));
            }
        };
        on("terse", self.terse, default.terse);
        on("lean-code", self.lean_code, default.lean_code);
        if let Some(effort) = self.effort {
            parts.push(format!("effort {}", effort.as_str()));
        }
        if let Some(effort) = self.review_effort {
            parts.push(format!("review-effort {}", effort.as_str()));
        }
        if self.carry_chars != default.carry_chars {
            parts.push(format!("carry-chars {}", self.carry_chars));
        }
        if self.resume_retry {
            parts.push("resume-retry on".to_string());
        }
        format!("; cost switches: {}", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let owned: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name: &str| owned.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    fn settled(flags: &CostFlags, file: &CostFlags, env: &[(&str, &str)]) -> Result<CostSettings, Fault> {
        flags.resolve(file, &env_of(env))
    }

    #[test]
    fn nothing_given_is_every_switch_at_its_default() {
        let settings = settled(&CostFlags::default(), &CostFlags::default(), &[]).unwrap();
        assert_eq!(settings, CostSettings::default());
        assert_eq!((settings.terse, settings.lean_code, settings.effort, settings.carry_chars, settings.resume_retry), (false, false, None, 1500, false));
        assert!(settings.is_default() && settings.line_suffix().is_empty());
        assert_eq!(settings.switches(), CostSwitches::default(), "the engine gets exactly its own defaults");
    }

    #[test]
    fn a_flag_beats_the_variable_which_beats_the_settings_file_which_beats_the_default() {
        let file = CostFlags { terse: Some(true), carry_chars: Some(700), effort: Some(Some(Effort::Low)), ..CostFlags::default() };
        // The file alone.
        let s = settled(&CostFlags::default(), &file, &[]).unwrap();
        assert_eq!((s.terse, s.carry_chars, s.effort), (true, 700, Some(Effort::Low)));
        // The variable over the file.
        let s = settled(&CostFlags::default(), &file, &[("NK_TERSE", "off"), ("NK_CARRY_CHARS", "500"), ("NK_EFFORT", "high")]).unwrap();
        assert_eq!((s.terse, s.carry_chars, s.effort), (false, 500, Some(Effort::High)));
        // The flag over the variable and the file.
        let flags = CostFlags { terse: Some(true), carry_chars: Some(300), effort: Some(None), ..CostFlags::default() };
        let s = settled(&flags, &file, &[("NK_TERSE", "off"), ("NK_CARRY_CHARS", "500"), ("NK_EFFORT", "high")]).unwrap();
        assert_eq!((s.terse, s.carry_chars, s.effort), (true, 300, None), "`default` said by flag is a choice, not a gap");
        // The switches a layer does not mention come from the next one down.
        let s = settled(&CostFlags { lean_code: Some(true), ..CostFlags::default() }, &file, &[("NK_RESUME_RETRY", "on")]).unwrap();
        assert_eq!((s.lean_code, s.resume_retry, s.terse), (true, true, true));
    }

    #[test]
    fn a_blank_variable_is_not_given() {
        let s = settled(&CostFlags::default(), &CostFlags::default(), &[("NK_TERSE", ""), ("NK_EFFORT", "  ")]).unwrap();
        assert_eq!(s, CostSettings::default());
    }

    #[test]
    fn a_bad_variable_is_refused_by_name_with_the_allowed_values() {
        for (name, value, allowed) in [
            ("NK_TERSE", "yes", "must be on or off, not `yes`"),
            ("NK_LEAN_CODE", "1", "must be on or off, not `1`"),
            ("NK_RESUME_RETRY", "true", "must be on or off, not `true`"),
            ("NK_EFFORT", "ultra", "must be default, low, medium or high, not `ultra`"),
            ("NK_CARRY_CHARS", "199", "must be a number from 200 to 20000, not `199`"),
            ("NK_CARRY_CHARS", "20001", "must be a number from 200 to 20000, not `20001`"),
            ("NK_CARRY_CHARS", "many", "must be a number from 200 to 20000, not `many`"),
        ] {
            let fault = settled(&CostFlags::default(), &CostFlags::default(), &[(name, value)]).unwrap_err();
            assert_eq!(fault.message, format!("{name}: {allowed}"));
        }
    }

    #[test]
    fn nothing_above_high_is_accepted_from_any_place() {
        for value in ["xhigh", "max"] {
            let fault = settled(&CostFlags::default(), &CostFlags::default(), &[("NK_EFFORT", value)]).unwrap_err();
            assert!(fault.message.starts_with("NK_EFFORT: must be default, low, medium or high") && fault.message.contains("above high"), "{fault}");
        }
    }

    #[test]
    fn a_flag_decides_its_switch_so_a_bad_variable_for_it_is_never_read() {
        let flags = CostFlags { terse: Some(true), ..CostFlags::default() };
        assert!(settled(&flags, &CostFlags::default(), &[("NK_TERSE", "garbage")]).unwrap().terse);
        assert!(settled(&CostFlags::default(), &CostFlags::default(), &[("NK_TERSE", "garbage")]).is_err());
    }

    #[test]
    fn the_limits_of_carry_chars_are_in_and_the_words_around_them_are_out() {
        assert_eq!(parse_carry_chars("200"), Ok(200));
        assert_eq!(parse_carry_chars(" 20000 "), Ok(20_000));
        assert_eq!(parse_carry_chars("1500"), Ok(1500));
        for bad in ["", "-5", "1e3", "300.5", "0"] {
            assert!(parse_carry_chars(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_gaps_of_one_layer_are_filled_from_the_next() {
        let upper = CostFlags { terse: Some(false), effort: Some(None), ..CostFlags::default() };
        let lower = CostFlags { terse: Some(true), lean_code: Some(true), effort: Some(Some(Effort::High)), carry_chars: Some(900), ..CostFlags::default() };
        let both = upper.over(&lower);
        assert_eq!((both.terse, both.lean_code, both.effort, both.carry_chars, both.resume_retry), (Some(false), Some(true), Some(None), Some(900), None));
    }

    #[test]
    fn the_settings_reach_the_engine_the_worker_and_the_report() {
        let s = CostSettings { terse: true, lean_code: true, effort: Some(Effort::Medium), review_effort: None, carry_chars: 300, resume_retry: true };
        assert_eq!(s.switches(), CostSwitches { terse: true, lean_code: true, carry_chars: 300, resume_retry: true, effort: "medium", review_effort: "default" });
        assert_eq!(s.words(), "terse on, lean-code on, effort medium, carry-chars 300, resume-retry on, review-effort default");
        assert_eq!(CostSettings::default().words(), "terse off, lean-code off, effort default, carry-chars 1500, resume-retry off, review-effort default");
        let mut config = WorkerConfig::default();
        assert_eq!(config.claude_effort, None);
        s.apply(&mut config);
        assert_eq!(config.claude_effort, Some(Effort::Medium));
        CostSettings::default().apply(&mut config);
        assert_eq!(config.claude_effort, None, "default puts the choice back to the program");
        let recorded = s.as_recorded();
        assert_eq!((recorded.terse.as_str(), recorded.lean_code.as_str(), recorded.effort.as_str()), ("on", "on", "medium"));
        assert_eq!((recorded.carry_chars.as_str(), recorded.resume_retry.as_str()), ("300", "on"));
        let default = CostSettings::default().as_recorded();
        assert_eq!((default.terse.as_str(), default.effort.as_str(), default.carry_chars.as_str()), ("off", "default", "1500"));
    }

    #[test]
    fn effort_flags_a_flag_beats_the_variable_which_beats_the_settings_file_which_beats_the_default_for_the_review_effort() {
        let file = CostFlags { review_effort: Some(Some(Effort::Low)), ..CostFlags::default() };
        let s = settled(&CostFlags::default(), &CostFlags::default(), &[]).unwrap();
        assert_eq!(s.review_effort, None, "the default");
        let s = settled(&CostFlags::default(), &file, &[]).unwrap();
        assert_eq!(s.review_effort, Some(Effort::Low), "the file");
        let s = settled(&CostFlags::default(), &file, &[("NK_REVIEW_EFFORT", "medium")]).unwrap();
        assert_eq!(s.review_effort, Some(Effort::Medium), "the variable over the file");
        let flags = CostFlags { review_effort: Some(Some(Effort::High)), ..CostFlags::default() };
        let s = settled(&flags, &file, &[("NK_REVIEW_EFFORT", "medium")]).unwrap();
        assert_eq!(s.review_effort, Some(Effort::High), "the flag over both");
        let said_default = CostFlags { review_effort: Some(None), ..CostFlags::default() };
        assert_eq!(settled(&said_default, &file, &[("NK_REVIEW_EFFORT", "medium")]).unwrap().review_effort, None, "`default` said out loud is a choice");
        // It is its own switch: the writers' does not decide it.
        let writers = CostFlags { effort: Some(Some(Effort::Low)), ..CostFlags::default() };
        let s = settled(&writers, &CostFlags::default(), &[("NK_EFFORT", "high")]).unwrap();
        assert_eq!((s.effort, s.review_effort), (Some(Effort::Low), None));
    }

    #[test]
    fn effort_flags_a_bad_review_effort_is_refused_by_name_and_nothing_above_high_is_accepted() {
        for (value, said) in [("ultra", "must be default, low, medium or high, not `ultra`"), ("max", "must be default, low, medium or high"), ("xhigh", "above high")] {
            let fault = settled(&CostFlags::default(), &CostFlags::default(), &[("NK_REVIEW_EFFORT", value)]).unwrap_err();
            assert!(fault.message.starts_with("NK_REVIEW_EFFORT: must be default, low, medium or high") && fault.message.contains(said), "{fault}");
        }
    }

    #[test]
    fn effort_flags_only_the_reviewers_configuration_holds_the_review_effort() {
        let s = CostSettings { effort: Some(Effort::Low), review_effort: Some(Effort::Medium), ..CostSettings::default() };
        let mut writers = WorkerConfig::default();
        s.apply(&mut writers);
        let reviewers = s.for_reviewers(&writers);
        assert_eq!((writers.claude_effort, reviewers.claude_effort), (Some(Effort::Low), Some(Effort::Medium)));
        let low_alone = CostSettings { effort: Some(Effort::Low), ..CostSettings::default() };
        let mut writers = WorkerConfig::default();
        low_alone.apply(&mut writers);
        assert_eq!((writers.claude_effort, low_alone.for_reviewers(&writers).claude_effort), (Some(Effort::Low), None), "`--effort low` alone leaves a reviewer at the default");
        assert_eq!(s.as_recorded().review_effort, "medium");
        assert_eq!(CostSettings::default().as_recorded().review_effort, "default");
        assert_eq!(s.line_suffix(), "; cost switches: effort low, review-effort medium");
        assert!(!CostSettings { review_effort: Some(Effort::Low), ..CostSettings::default() }.is_default());
    }

    #[test]
    fn the_line_names_only_what_is_not_at_its_default() {
        let s = CostSettings { terse: true, effort: Some(Effort::High), carry_chars: 300, ..CostSettings::default() };
        assert_eq!(s.line_suffix(), "; cost switches: terse on, effort high, carry-chars 300");
    }
}
