//! The reasoning effort of a Claude worker.
//!
//! Claude Code 2.1.328 takes `--effort <level>` (`low`, `medium`, `high`, `xhigh`, `max`), in a headless
//! run (`-p`) as in a session. A value it does not know is not an error there, only a warning on stderr
//! and the default effort, so a bad value must be refused here, before anything starts. The house rule
//! is that work that ships never runs above `high`: the two values above it exist in the program and
//! have no variant here, so no configuration can ask for them.

/// An effort nk may start a Claude worker with. "Default" is not one: it is `None`, and leaves the
/// argument out so the program chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    /// The word the program takes for this effort, and the word a person writes.
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
        }
    }

    /// Reads `default`, `low`, `medium` or `high` (in any case, trimmed). `Ok(None)` is `default`. Anything else is
    /// an `Err` that is one sentence naming the allowed words; `xhigh` and `max` get the reason they are not among them.
    pub fn parse(text: &str) -> Result<Option<Effort>, String> {
        let word = text.trim().to_ascii_lowercase();
        match word.as_str() {
            "default" => Ok(None),
            "low" => Ok(Some(Effort::Low)),
            "medium" => Ok(Some(Effort::Medium)),
            "high" => Ok(Some(Effort::High)),
            "xhigh" | "max" => Err(format!(
                "must be default, low, medium or high, not `{}`: nk never starts a worker above high, because past high the model second-guesses itself and costs far more",
                text.trim()
            )),
            _ => Err(format!("must be default, low, medium or high, not `{}`", text.trim())),
        }
    }
}
