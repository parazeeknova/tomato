use regex_lite::Regex;
use thiserror::Error;

/// Validated conventional commit header components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCommit {
    /// Lowercase commit type (e.g. `feat`, `fix`, `chore`).
    pub(crate) kind: String,
    /// Uppercase scope inside brackets (e.g. `BOOTSTRAP`, `AUTH`, `INIT`).
    pub(crate) scope: String,
    /// Summary text following `: `.
    pub(crate) summary: String,
}

/// Errors returned when a commit message violates the repository convention.
#[derive(Debug, Error)]
pub(crate) enum CommitMsgError {
    /// Commit message is empty after stripping comments.
    #[error("commit message cannot be empty")]
    Empty,
    /// Commit header does not match `<type>[<SCOPE>]: <summary>`.
    #[error(
        "invalid commit header '{header}'\n\
         expected format: <type>[<SCOPE>]: <summary>\n\
         allowed types: feat, fix, chore, docs, refactor, test, perf, ci, build, style, revert\n\
         scope must be UPPERCASE (A-Z, 0-9, _, -)\n\
         examples:\n  \
           chore[BOOTSTRAP]: add workspace lint and formatter config\n  \
           fix[AUTH]: reject expired jwt bearer tokens\n  \
           feat[INIT]: scaffold axum router and health endpoint"
    )]
    InvalidHeader {
        /// First non-comment line found in the commit message.
        header: String,
    },
    /// Summary text after `: ` is too short.
    #[error("commit summary '{0}' must be at least 3 characters")]
    SummaryTooShort(String),
    /// Internal regex compilation error.
    #[error("regex compilation failed: {0}")]
    Regex(#[from] regex_lite::Error),
}

const COMMIT_HEADER_PATTERN: &str =
    r"^(feat|fix|chore|docs|refactor|test|perf|ci|build|style|revert)\[([A-Z][A-Z0-9_-]*)\]: (.+)$";

/// Validates a raw git commit message against `<type>[<SCOPE>]: <summary>`.
///
/// Comment lines beginning with `#` are ignored. Git-generated `Merge `,
/// `Revert "`, `fixup! `, and `squash! ` headers are permitted.
///
/// # Errors
///
/// Returns [`CommitMsgError`] if the message is empty or non-conforming.
pub(crate) fn validate_commit_message(raw: &str) -> Result<Option<ParsedCommit>, CommitMsgError> {
    let header = raw
        .lines()
        .map(str::trim_end)
        .find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .map(str::trim);

    let Some(header) = header else {
        return Err(CommitMsgError::Empty);
    };

    if header.starts_with("Merge ")
        || header.starts_with("Revert \"")
        || header.starts_with("fixup! ")
        || header.starts_with("squash! ")
    {
        return Ok(None);
    }

    let regex = Regex::new(COMMIT_HEADER_PATTERN)?;
    let Some(caps) = regex.captures(header) else {
        return Err(CommitMsgError::InvalidHeader {
            header: header.to_owned(),
        });
    };

    let (Some(kind), Some(scope), Some(summary)) = (caps.get(1), caps.get(2), caps.get(3)) else {
        return Err(CommitMsgError::InvalidHeader {
            header: header.to_owned(),
        });
    };

    let summary_text = summary.as_str().trim();
    if summary_text.len() < 3 {
        return Err(CommitMsgError::SummaryTooShort(summary_text.to_owned()));
    }

    Ok(Some(ParsedCommit {
        kind: kind.as_str().to_owned(),
        scope: scope.as_str().to_owned(),
        summary: summary_text.to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_expected_commit_formats() -> Result<(), CommitMsgError> {
        let parsed = validate_commit_message("chore[BOOTSTRAP]: added fluff")?;
        assert_eq!(
            parsed,
            Some(ParsedCommit {
                kind: "chore".to_owned(),
                scope: "BOOTSTRAP".to_owned(),
                summary: "added fluff".to_owned(),
            })
        );

        let auth = validate_commit_message("fix[AUTH]: reject invalid jwt\n\n# git comment")?;
        assert_eq!(auth.map(|c| c.scope), Some("AUTH".to_owned()));

        let init = validate_commit_message("feat[INIT]: scaffold axum server")?;
        assert_eq!(init.map(|c| c.kind), Some("feat".to_owned()));

        assert!(validate_commit_message("Merge branch 'main' into feat/orders")?.is_none());
        Ok(())
    }

    #[test]
    fn rejects_invalid_commit_formats() {
        let invalid_cases = [
            "",
            "# only comment\n",
            "feat(init): wrong bracket style",
            "feat[init]: lowercase scope",
            "FEAT[INIT]: uppercase type",
            "chore[BOOTSTRAP]:missing space after colon",
            "unknown[CORE]: invalid type",
            "chore[]: empty scope",
            "chore[BOOTSTRAP]: ok",
            "just a random message",
        ];

        for msg in invalid_cases {
            assert!(
                validate_commit_message(msg).is_err(),
                "expected '{msg}' to be rejected"
            );
        }
    }
}
