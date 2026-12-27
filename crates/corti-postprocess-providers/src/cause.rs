use std::array::TryFromSliceError;
use std::fmt::Display;
use std::str::Utf8Error;

use corti_postprocess::{IdentifierError, PricingError};

use crate::chatgpt::ChatGptStoreError;
use crate::common::CacheKeyError;
use crate::transport::{AccessTokenError, HttpBuildError};

/// An error whose description can't carry a credential, a transcript or a provider body.
pub(crate) trait SafeCause {
    fn describe(&self) -> String;
}

macro_rules! displayed {
    ($($error:ty),+ $(,)?) => {
        $(impl SafeCause for $error {
            fn describe(&self) -> String {
                self.to_string()
            }
        })+
    };
}

displayed!(
    AccessTokenError,
    CacheKeyError,
    ChatGptStoreError,
    HttpBuildError,
    IdentifierError,
    PricingError,
    TryFromSliceError,
    Utf8Error,
    url::ParseError,
);

// serde_json's message can quote the body it refused.
impl SafeCause for serde_json::Error {
    fn describe(&self) -> String {
        format!(
            "{:?} at line {} column {}",
            self.classify(),
            self.line(),
            self.column()
        )
    }
}

// The message names the byte it refused, which here is a byte of a token.
impl SafeCause for base64::DecodeError {
    fn describe(&self) -> String {
        "invalid base64".to_owned()
    }
}

/// Logs `cause` where a sanitized outcome replaces it, then hands the outcome back.
pub(crate) fn coded<C: Display>(cause: &impl SafeCause, outcome: C) -> C {
    tracing::warn!(
        target: "corti::hosted",
        cause = cause.describe(),
        %outcome,
        "hosted provider step failed"
    );
    outcome
}
