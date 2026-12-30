//! Reads a provider's answer as far as its [`AnswerLimits`] go. One that
//! passes a limit is a failure, [`LlmError::AnswerLimit`], and none of it is
//! passed on.

use std::time::Duration;

use reqwest::{RequestBuilder, Response};
use tokio::time::{Instant, timeout_at};

use super::LlmError;
use crate::address_guard::Refused;

const MIB: usize = 1 << 20;

/// Bytes and time for reading why a request was refused.
const REFUSAL_BYTES: usize = MIB;
const REFUSAL_TIME: Duration = Duration::from_secs(30);

/// The most an answer may take.
///
/// The longest a model gives at once is some 400,000 tokens: about 2 MB of
/// text, and 5 MB with its reasoning beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerLimits {
    /// A stream as it is sent, with what stands around each token.
    pub stream_bytes: usize,
    /// An answer that is not streamed, or all that is kept of a stream.
    pub answer_bytes: usize,
    /// One event of a stream, which stands on a line.
    pub line_bytes: usize,
    /// Bytes of the arguments of one tool call.
    pub argument_bytes: usize,
    /// Time to the first byte of a streamed answer. An answer that is not
    /// streamed is written before it is sent, so it has `whole`.
    pub first_byte: Duration,
    /// Time between two parts of an answer.
    pub silence: Duration,
    /// Time for all of an answer.
    pub whole: Duration,
    /// How long a call the provider fails with a `5xx` is tried again, the
    /// pauses included; `None` is ten times, over half an hour.
    pub retry_for: Option<Duration>,
}

impl AnswerLimits {
    /// For a provider the fleet configures: above any answer a model gives,
    /// and as long as the client has always waited.
    pub const CONFIGURED: Self = Self {
        // Some 600 bytes of event around each token.
        stream_bytes: 256 * MIB,
        answer_bytes: 32 * MIB,
        line_bytes: 16 * MIB,
        argument_bytes: 8 * MIB,
        first_byte: Duration::from_secs(7200),
        silence: Duration::from_secs(3600),
        whole: Duration::from_secs(7200),
        retry_for: None,
    };

    /// For an address someone else chose: the same models, with less held in
    /// memory and an hour for a slow one, which may be silent long.
    pub const GUARDED: Self = Self {
        stream_bytes: 256 * MIB,
        answer_bytes: 8 * MIB,
        line_bytes: 8 * MIB,
        argument_bytes: 4 * MIB,
        first_byte: Duration::from_secs(1800),
        silence: Duration::from_secs(600),
        whole: Duration::from_secs(3600),
        // A round waits for each of its agents.
        retry_for: Some(Duration::from_secs(60)),
    };
}

/// The limit an answer passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AnswerLimit {
    #[error("bytes")]
    Bytes,
    #[error("bytes of a line")]
    Line,
    #[error("bytes of a tool call's arguments")]
    Arguments,
    #[error("time to the first byte")]
    FirstByte,
    #[error("time between two parts")]
    Silence,
    #[error("time")]
    Whole,
}

impl AnswerLimit {
    /// Fails once `bytes` are more than `most`.
    pub(super) fn hold(self, bytes: usize, most: usize) -> Result<(), LlmError> {
        if bytes > most {
            return Err(LlmError::AnswerLimit(self));
        }
        Ok(())
    }
}

/// An answer that has begun.
pub(super) struct Answer<'a> {
    pub(super) response: Response,
    limits: &'a AnswerLimits,
    most: usize,
    read: usize,
    kept: usize,
    line: Vec<u8>,
    whole_by: Instant,
    /// When the next part is due, and the limit it passes when it is late.
    due: (Instant, AnswerLimit),
}

impl<'a> Answer<'a> {
    /// Sends `request` and waits for its answer to begin.
    pub(super) async fn to(
        request: RequestBuilder,
        limits: &'a AnswerLimits,
        streamed: bool,
    ) -> Result<Self, LlmError> {
        let whole_by = Instant::now() + limits.whole;
        let (most, due) = if streamed {
            let first = sooner(limits.first_byte, AnswerLimit::FirstByte, whole_by);
            (limits.stream_bytes, first)
        } else {
            (limits.answer_bytes, (whole_by, AnswerLimit::Whole))
        };
        Ok(Self {
            response: in_time(due, request.send()).await?,
            limits,
            most,
            read: 0,
            kept: 0,
            line: Vec::new(),
            whole_by,
            due,
        })
    }

    async fn part(&mut self) -> Result<Option<bytes::Bytes>, LlmError> {
        let part = in_time(self.due, self.response.chunk()).await?;
        self.read += part.as_ref().map_or(0, |part| part.len());
        AnswerLimit::Bytes.hold(self.read, self.most)?;
        self.due = sooner(self.limits.silence, AnswerLimit::Silence, self.whole_by);
        Ok(part)
    }

    /// The whole body.
    pub(super) async fn text(mut self) -> Result<String, LlmError> {
        let mut body = Vec::new();
        while let Some(part) = self.part().await? {
            body.extend_from_slice(&part);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// The body of a refusal, empty when it is too long or too slow.
    pub(super) async fn refusal(mut self) -> String {
        self.most = REFUSAL_BYTES;
        self.whole_by = self.whole_by.min(Instant::now() + REFUSAL_TIME);
        self.due = (self.whole_by, AnswerLimit::Whole);
        self.text().await.unwrap_or_default()
    }

    /// The lines the next part of a stream completes; `None` at its end.
    pub(super) async fn lines(&mut self) -> Result<Option<Vec<String>>, LlmError> {
        let Some(part) = self.part().await? else {
            return Ok(None);
        };
        let mut lines = Vec::new();
        let mut pieces = part.split(|byte| *byte == b'\n').peekable();
        while let Some(piece) = pieces.next() {
            self.line.extend_from_slice(piece);
            AnswerLimit::Line.hold(self.line.len(), self.limits.line_bytes)?;
            if pieces.peek().is_some() {
                let line = std::mem::take(&mut self.line);
                lines.push(String::from_utf8_lossy(&line).trim().to_string());
            }
        }
        Ok(Some(lines))
    }

    /// Counts `bytes` more of a stream as kept.
    pub(super) fn keep(&mut self, bytes: usize) -> Result<(), LlmError> {
        self.kept += bytes;
        AnswerLimit::Bytes.hold(self.kept, self.limits.answer_bytes)
    }
}

/// `wait` from now, or the end of the whole answer when that is sooner.
fn sooner(wait: Duration, limit: AnswerLimit, whole_by: Instant) -> (Instant, AnswerLimit) {
    let by = Instant::now() + wait;
    if by < whole_by {
        (by, limit)
    } else {
        (whole_by, AnswerLimit::Whole)
    }
}

async fn in_time<T>(
    (by, limit): (Instant, AnswerLimit),
    part: impl Future<Output = reqwest::Result<T>>,
) -> Result<T, LlmError> {
    let part = timeout_at(by, part).await;
    part.map_err(|_| LlmError::AnswerLimit(limit))?
        .map_err(|e| match Refused::of(&e) {
            Some(refused) => refused.into(),
            // The client's own time for a request, which covers its answer.
            None if e.is_timeout() && !e.is_connect() => LlmError::AnswerLimit(AnswerLimit::Whole),
            None => LlmError::Transport(Box::new(e)),
        })
}

impl From<Refused> for LlmError {
    /// A name that does not resolve now may do so later, so it is tried again
    /// as any failed connection is.
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Unresolved => Self::Transport(Box::new(refused)),
            Refused::Shape | Refused::NotAllowed => Self::Other(Box::new(refused)),
        }
    }
}
