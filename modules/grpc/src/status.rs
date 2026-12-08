// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A call's status: gRPC's codes, chosen by the SQLSTATE of what failed.

use nucleus_web::Reply;

/// gRPC's status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Code {
    /// Done.
    Ok = 0,
    /// Cancelled by the caller.
    Cancelled = 1,
    /// Not known otherwise.
    Unknown = 2,
    /// The request is wrong.
    InvalidArgument = 3,
    /// Out of time.
    DeadlineExceeded = 4,
    /// Not there.
    NotFound = 5,
    /// There already.
    AlreadyExists = 6,
    /// Not allowed.
    PermissionDenied = 7,
    /// Out of a resource.
    ResourceExhausted = 8,
    /// Not in a state to.
    FailedPrecondition = 9,
    /// A conflict: try again.
    Aborted = 10,
    /// Not done here.
    Unimplemented = 12,
    /// Went wrong here.
    Internal = 13,
    /// Not available now.
    Unavailable = 14,
    /// Not logged in.
    Unauthenticated = 16,
}

/// A status: its code, message and the SQLSTATE behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Its code.
    pub code: Code,
    /// Its message.
    pub message: String,
    /// The SQLSTATE, when the database said it.
    pub sqlstate: Option<String>,
}

impl Status {
    /// A status without a SQLSTATE.
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            sqlstate: None,
        }
    }

    /// Done.
    pub fn ok() -> Self {
        Self::new(Code::Ok, "")
    }

    /// A request that does not decode.
    pub fn invalid(why: &str) -> Self {
        Self::new(Code::InvalidArgument, why)
    }

    /// A login refused, as `nucleus-web` says it: its text is
    /// `SQLSTATE: message`.
    pub fn refused(reply: Reply) -> Self {
        let text = String::from_utf8_lossy(&reply.body).trim().to_string();
        match text.split_once(": ") {
            Some((code, message)) if code.len() == 5 => Self {
                code: code_of(code),
                message: message.into(),
                sqlstate: Some(code.into()),
            },
            _ => Self::new(
                match reply.status {
                    401 => Code::Unauthenticated,
                    503 => Code::Unavailable,
                    400 => Code::InvalidArgument,
                    _ => Code::PermissionDenied,
                },
                text,
            ),
        }
    }
}

impl From<nucleus_sql::ext::Error> for Status {
    fn from(e: nucleus_sql::ext::Error) -> Self {
        let message = match &e.hint {
            Some(h) => format!("{} ({h})", e.message),
            None => e.message.clone(),
        };
        Self {
            code: code_of(e.code),
            message,
            sqlstate: Some(e.code.into()),
        }
    }
}

/// gRPC's code for a SQLSTATE.
pub fn code_of(sqlstate: &str) -> Code {
    match sqlstate {
        "42501" => Code::PermissionDenied,
        "42P01" | "42704" | "3D000" => Code::NotFound,
        "23505" | "42P07" | "42710" => Code::AlreadyExists,
        "40001" | "40P01" => Code::Aborted,
        "57014" => Code::DeadlineExceeded,
        "0A000" => Code::Unimplemented,
        "57P01" | "57P03" => Code::Unavailable,
        "XX000" => Code::Internal,
        s if s.starts_with("28") => Code::Unauthenticated,
        s if s.starts_with("23") || s.starts_with("25") || s.starts_with("55") => {
            Code::FailedPrecondition
        }
        s if s.starts_with("53") || s.starts_with("54") => Code::ResourceExhausted,
        s if s.starts_with("08") => Code::Unavailable,
        s if s.starts_with("22") || s.starts_with("42") || s.starts_with("2F") => {
            Code::InvalidArgument
        }
        s if s.starts_with("XX") => Code::Internal,
        _ => Code::Unknown,
    }
}

/// `grpc-message`'s encoding: bytes outside `' '..='~'`, and `%`, as
/// `%XX`.
pub fn percent(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if (b' '..=b'~').contains(&b) && b != b'%' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_by_sqlstate() {
        for (state, code) in [
            ("42501", Code::PermissionDenied),
            ("42P01", Code::NotFound),
            ("23505", Code::AlreadyExists),
            ("23503", Code::FailedPrecondition),
            ("40001", Code::Aborted),
            ("57014", Code::DeadlineExceeded),
            ("0A000", Code::Unimplemented),
            ("28P01", Code::Unauthenticated),
            ("53400", Code::ResourceExhausted),
            ("54000", Code::ResourceExhausted),
            ("08006", Code::Unavailable),
            ("42601", Code::InvalidArgument),
            ("22012", Code::InvalidArgument),
            ("XX000", Code::Internal),
            ("P0001", Code::Unknown),
        ] {
            assert_eq!(code_of(state), code, "{state}");
        }
        assert_eq!(percent("a%b é\n"), "a%25b %C3%A9%0A");
        let s = Status::refused(Reply::text(401, "28P01: password authentication failed"));
        assert_eq!(
            (s.code, s.message.as_str(), s.sqlstate.as_deref()),
            (
                Code::Unauthenticated,
                "password authentication failed",
                Some("28P01")
            )
        );
        let s = Status::refused(Reply::text(400, "a malformed Basic authorization"));
        assert_eq!(s.code, Code::InvalidArgument);
    }
}
