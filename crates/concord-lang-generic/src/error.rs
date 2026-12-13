use std::fmt;
use std::time::Duration;

/// Why a pack could not be loaded or a file could not be extracted.
///
/// The public functions return `anyhow::Result`; this is the error inside,
/// for callers and tests that need the reason rather than the message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExtractError {
    /// The grammar name is not `^[a-z0-9][a-z0-9_-]{0,31}$`.
    InvalidName(String),
    /// The WebAssembly bytes are not a grammar exporting this name.
    Grammar { name: String, reason: String },
    /// The tags query does not compile against the grammar.
    Query { name: String, reason: String },
    /// The source text is over `Limits::max_source_bytes`.
    SourceTooLarge { bytes: usize, max: usize },
    /// The parse did not finish within `Limits::parse_budget`.
    ParseStopped { budget: Duration },
    /// The query had more matches in progress than `Limits::max_matches`.
    MatchLimitExceeded { limit: u32 },
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractError::InvalidName(name) => write!(
                f,
                "invalid grammar name {name:?}: expected a lower-case letter or digit, \
                 then up to 31 of lower-case letters, digits, `_` and `-`"
            ),
            ExtractError::Grammar { name, reason } => {
                write!(f, "cannot load grammar `{name}`: {reason}")
            }
            ExtractError::Query { name, reason } => {
                write!(f, "tags query does not fit grammar `{name}`: {reason}")
            }
            ExtractError::SourceTooLarge { bytes, max } => {
                write!(f, "source is {bytes} bytes, over the limit of {max}")
            }
            ExtractError::ParseStopped { budget } => {
                write!(f, "parse did not finish within {budget:?}")
            }
            ExtractError::MatchLimitExceeded { limit } => {
                write!(f, "tags query exceeded {limit} matches in progress")
            }
        }
    }
}

impl std::error::Error for ExtractError {}
