//! Why an agent's model could not answer, as its CLI reported it.

/// A model that could not answer: its account is at a usage limit, or the
/// model is overloaded.
///
/// An agent attaches it to the error it gives up with; the worker reads it
/// back to send the failure's reason and reset time with the failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unavailable {
    /// The model account reached a usage limit. `resets` is the reset time as
    /// the notice wrote it, e.g. `7am (Europe/Madrid)`.
    LimitReached { resets: Option<String> },
    /// The model is overloaded and did not answer.
    ModelDown,
}

impl Unavailable {
    /// What a limit or overload notice in `text` reports.
    pub(crate) fn of(text: &str) -> Self {
        let lower = text.to_lowercase();
        if lower.contains("overloaded") && !lower.contains("limit") {
            return Self::ModelDown;
        }
        Self::LimitReached {
            resets: resets_in(text),
        }
    }

    /// The failure reason sent with the failure: `limit_reached` or
    /// `model_unavailable`.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::LimitReached { .. } => "limit_reached",
            Self::ModelDown => "model_unavailable",
        }
    }

    /// When the limit resets, when the notice said.
    pub(crate) fn resets(&self) -> Option<&str> {
        match self {
            Self::LimitReached { resets } => resets.as_deref(),
            Self::ModelDown => None,
        }
    }
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitReached { resets: Some(at) } => write!(
                f,
                "the model account reached its usage limit, which resets {at}"
            ),
            Self::LimitReached { resets: None } => {
                write!(f, "the model account reached its usage limit")
            }
            Self::ModelDown => write!(f, "the model is not answering"),
        }
    }
}

/// The text after `resets ` up to the end of its line, e.g. `7am
/// (Europe/Madrid)` in `You've hit your 5-hour limit · resets 7am
/// (Europe/Madrid)`.
fn resets_in(text: &str) -> Option<String> {
    const MARK: &str = "resets ";
    let at = text.find(MARK).or_else(|| text.find("Resets "))? + MARK.len();
    let rest = text.get(at..)?.lines().next()?;
    let when = rest.trim().trim_end_matches(['.', '"', '\'']).trim();
    (!when.is_empty()).then(|| when.chars().take(60).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTICE: &str = "You've hit your 5-hour limit · resets 7am (Europe/Madrid)";

    #[test]
    fn a_limit_notice_names_the_limit_and_its_reset() {
        let said = Unavailable::of(NOTICE);
        assert_eq!(said.reason(), "limit_reached");
        assert_eq!(said.resets(), Some("7am (Europe/Madrid)"));
        assert_eq!(
            said.to_string(),
            "the model account reached its usage limit, which resets 7am (Europe/Madrid)"
        );
    }

    #[test]
    fn a_limit_without_a_reset_time_has_none() {
        let said = Unavailable::of("rate_limit_error: usage limit reached");
        assert_eq!(said.resets(), None);
        assert_eq!(
            said.to_string(),
            "the model account reached its usage limit"
        );
    }

    #[test]
    fn the_reset_ends_with_its_line() {
        let said = Unavailable::of("process exited: resets 3pm.\nmore output");
        assert_eq!(said.resets(), Some("3pm"));
        assert_eq!(Unavailable::of("resets \nnext").resets(), None);
    }

    #[test]
    fn an_overload_is_a_model_that_does_not_answer() {
        let said = Unavailable::of("overloaded_error: Overloaded");
        assert_eq!(said, Unavailable::ModelDown);
        assert_eq!(said.reason(), "model_unavailable");
        assert_eq!(said.resets(), None);
        assert_eq!(said.to_string(), "the model is not answering");
    }
}
