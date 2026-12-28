//! A seat request the model provider refused under its usage policy.
//!
//! Claude Code reports such a refusal by exiting 1 with an `API Error:` line
//! that names the provider's safeguards and its usage policy. The provider
//! asks for a new session, since later messages of the refused one may be
//! refused too: the seat asks once more in a new session, and a second
//! refusal fails the task with [`Refused`] attached.

/// The stable words of the provider's refusal notice, in lowercase. A run
/// that exits 1 with any of them in its report was refused.
pub const REFUSAL_MARKERS: &[&str] = &["safeguards flagged", "anthropic.com/legal/aup"];

const REFUSAL_EXIT_CODE: i32 = 1;

/// Sent as `reason` on the task's `.failed` marker, so the orchestrator can
/// seat another agent, and logged as the seat's `refusal` field.
pub const REFUSED_REASON: &str = "request_refused";

/// The provider refused the seat's request. Attached as context to the error
/// of the refused run; its `Display` carries the provider's sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    sentence: String,
}

impl Refused {
    /// The refusal of a run that exited with `exit_code` and reported
    /// `reported`: the line holding a [`REFUSAL_MARKERS`] entry, from its
    /// `API Error:` prefix on, when the run exited 1.
    pub fn from_exit(exit_code: i32, reported: &str) -> Option<Self> {
        const PREFIX: &str = "api error:";
        if exit_code != REFUSAL_EXIT_CODE {
            return None;
        }
        let line = reported.lines().find(|line| {
            let lower = line.to_ascii_lowercase();
            REFUSAL_MARKERS.iter().any(|marker| lower.contains(marker))
        })?;
        let sentence = match line.to_ascii_lowercase().find(PREFIX) {
            Some(at) => &line[at + PREFIX.len()..],
            None => line,
        };
        Some(Self {
            sentence: sentence.trim().to_string(),
        })
    }

    /// The notice as the provider wrote it, after its `API Error:` prefix.
    pub fn sentence(&self) -> &str {
        &self.sentence
    }

    /// The reason the worker sends with the failure: [`REFUSED_REASON`].
    pub fn reason(&self) -> &'static str {
        REFUSED_REASON
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the model provider refused the request: {}",
            self.sentence
        )
    }
}

#[cfg(test)]
mod tests;
