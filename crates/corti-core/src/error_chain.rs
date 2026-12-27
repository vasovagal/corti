use std::error::Error;
use std::fmt;

/// Prints an error followed by each of its causes, separated by `: `.
pub struct ErrorChain<'a>(pub &'a (dyn Error + 'static));

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut cause = self.0.source();
        while let Some(error) = cause {
            write!(f, ": {error}")?;
            cause = error.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("reading the recording")]
    struct Reading(#[source] std::io::Error);

    #[test]
    fn every_cause_is_printed_in_order() {
        let error = Reading(std::io::Error::other("disk went away"));
        assert_eq!(
            ErrorChain(&error).to_string(),
            "reading the recording: disk went away"
        );
    }
}
