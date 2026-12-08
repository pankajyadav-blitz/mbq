//! Exit codes (spec §10): 0 ok, 1 usage/API/SQL error, 2 blocked by the guard,
//! 3 auth failure, 4 cancelled. Errors carry their kind through `anyhow` and
//! `main` maps the first one it finds in the chain to the process exit code.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Usage,
    Api,
    Blocked,
    Auth,
    Cancelled,
}

impl Kind {
    pub fn exit_code(self) -> i32 {
        match self {
            Kind::Usage | Kind::Api => 1,
            Kind::Blocked => 2,
            Kind::Auth => 3,
            Kind::Cancelled => 4,
        }
    }
}

#[derive(Debug)]
pub struct MbqError {
    pub kind: Kind,
    pub message: String,
}

impl fmt::Display for MbqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MbqError {}

pub fn err(kind: Kind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(MbqError {
        kind,
        message: message.into(),
    })
}

pub fn usage(message: impl Into<String>) -> anyhow::Error {
    err(Kind::Usage, message)
}
pub fn api(message: impl Into<String>) -> anyhow::Error {
    err(Kind::Api, message)
}
pub fn blocked(message: impl Into<String>) -> anyhow::Error {
    err(Kind::Blocked, message)
}
pub fn auth(message: impl Into<String>) -> anyhow::Error {
    err(Kind::Auth, message)
}
pub fn cancelled(message: impl Into<String>) -> anyhow::Error {
    err(Kind::Cancelled, message)
}

/// The exit code for an error: the kind of the first `MbqError` in the chain, else 1.
pub fn exit_code_of(error: &anyhow::Error) -> i32 {
    kind_of(error).map(Kind::exit_code).unwrap_or(1)
}

pub fn kind_of(error: &anyhow::Error) -> Option<Kind> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<MbqError>())
        .map(|e| e.kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn exit_codes_follow_the_spec() {
        assert_eq!(exit_code_of(&usage("x")), 1);
        assert_eq!(exit_code_of(&api("x")), 1);
        assert_eq!(exit_code_of(&blocked("x")), 2);
        assert_eq!(exit_code_of(&auth("x")), 3);
        assert_eq!(exit_code_of(&cancelled("x")), 4);
        assert_eq!(exit_code_of(&anyhow::anyhow!("plain")), 1);
    }

    #[test]
    fn kind_survives_context() {
        let wrapped = Err::<(), _>(blocked("over"))
            .context("running")
            .unwrap_err();
        assert_eq!(exit_code_of(&wrapped), 2);
    }
}
