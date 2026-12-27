use std::{fmt, io};

#[derive(Debug)]
pub enum ForestError {
    Git {
        args: String,
        stderr: String,
    },
    Spawn {
        program: String,
        source: io::Error,
    },
    CommandFailed {
        command: String,
        stdout: String,
        stderr: String,
    },
    OutputLimit(&'static str),
    NoGitTargets,
    Uninitialized,
    NotCheckoutRoot,
}

impl ForestError {
    // Only Git's own C-locale diagnostic permits falling back to a plain
    // directory. Arguments, paths and surrounding anyhow context are not evidence.
    pub fn is_not_repository(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref::<Self>(), Some(Self::Git { stderr, .. })
            if stderr.lines().any(|line| line.starts_with("fatal: not a git repository")))
    }
}

impl fmt::Display for ForestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git { args, stderr } => write!(f, "git {args}: {}", stderr.trim_end()),
            Self::Spawn { program, source } => write!(f, "spawn {program}: {source}"),
            Self::CommandFailed {
                command,
                stdout,
                stderr,
            } => {
                let message = format!("{stdout}\nCommand failed: {command}\n{stderr}");
                f.write_str(message.trim())
            }
            Self::OutputLimit(stream) => write!(f, "{stream} maxBuffer length exceeded"),
            Self::NoGitTargets => {
                f.write_str("Only ordinary directories selected; choose a Git repository")
            }
            Self::Uninitialized => f.write_str("Error: Submodule not initialized"),
            Self::NotCheckoutRoot => f.write_str("Error: Not a checkout root"),
        }
    }
}

impl std::error::Error for ForestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_git_diagnostics_allow_non_repository_fallback() {
        let failure = ForestError::Git {
            args: "rev-parse --show-toplevel".into(),
            stderr:
                "warning: no config\nfatal: not a git repository (or any parent directory): .git\n"
                    .into(),
        };
        let error = anyhow::Error::new(failure).context("discovering workspace");
        assert!(ForestError::is_not_repository(&error));

        let failure = ForestError::Git {
            args: "config -f 'not a git repository'".into(),
            stderr: "fatal: bad config line 2\n".into(),
        };
        assert!(!ForestError::is_not_repository(&failure.into()));
        assert!(!ForestError::is_not_repository(&anyhow::anyhow!(
            "fatal: not a git repository"
        )));
    }

    #[test]
    fn command_failure_preserves_both_streams() {
        let failure = ForestError::CommandFailed {
            command: "git status".into(),
            stdout: "partial output\n".into(),
            stderr: "failed\n".into(),
        };
        assert_eq!(
            failure.to_string(),
            "partial output\n\nCommand failed: git status\nfailed"
        );
    }
}
