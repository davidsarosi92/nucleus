// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL errors, with PostgreSQL's SQLSTATE codes so clients understand them.

use std::fmt;

/// A SQL error: a SQLSTATE code, a message, and perhaps a hint — what to
/// do about it ([`crate::hint`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// The five-character SQLSTATE.
    pub code: &'static str,
    /// The message.
    pub message: String,
    /// What to do about it: the name meant, the cast that would work.
    pub hint: Option<String>,
    /// The rest, seldom there.
    pub more: Option<Box<More>>,
}

/// What else an error says ([`Error::more`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct More {
    /// Its cause in more words.
    pub detail: Option<String>,
    /// Where in a routine it came about, the innermost first, a line each.
    pub context: Option<String>,
    /// What it is about.
    pub schema: Option<String>,
    /// See `schema`.
    pub table: Option<String>,
    /// See `schema`.
    pub column: Option<String>,
    /// See `schema`.
    pub datatype: Option<String>,
    /// See `schema`.
    pub constraint: Option<String>,
}

impl Error {
    /// The same error with `hint`.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(crate::schemas::for_people(hint.into()));
        self
    }

    /// The same error with `detail`.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.more_mut().detail = Some(crate::schemas::for_people(detail.into()));
        self
    }

    /// Whether it says something of the moment, and not of what met it (a
    /// constraint, a right, a type, a function's own refusal): cancelled
    /// or the client gone (57), another transaction (40, but a
    /// constraint's own; a lock, a snapshot too old), what the server or
    /// another one lacks (53, 58, 08, a damaged page), a database that
    /// takes no writes now.  The same may pass when it is tried again.
    pub(crate) fn of_the_moment(&self) -> bool {
        match self.code {
            "40002" => false,
            "55P03" | "55006" | "72000" | "25006" | "XX001" | "XX002" => true,
            code => matches!(&code[..2], "08" | "40" | "53" | "57" | "58"),
        }
    }

    /// The rest of what it says, to be added to.
    pub fn more_mut(&mut self) -> &mut More {
        self.more.get_or_insert_default()
    }

    /// Its detail, if it has one.
    pub fn detail(&self) -> Option<&str> {
        self.more.as_ref()?.detail.as_deref()
    }

    /// Where in a routine it came about, if it did.
    pub fn context(&self) -> Option<&str> {
        self.more.as_ref()?.context.as_deref()
    }

    /// The same error, come about in `what`: a line after those there.
    pub fn with_context(mut self, what: &str) -> Self {
        /// The most kept of it.
        const MOST: usize = 64 << 10;
        let context = self.more_mut().context.get_or_insert_default();
        if context.len() + what.len() < MOST {
            if !context.is_empty() {
                context.push('\n');
            }
            context.push_str(what);
        }
        self
    }

    fn of_object(mut self, name: &str) -> (Self, String) {
        let (schema, plain) = crate::schemas::split(name);
        self.more_mut().schema = Some(schema.to_string());
        (self, plain.to_string())
    }

    /// The same error, of `constraint` of table `table`.
    pub fn of_constraint(self, table: &str, constraint: &str) -> Self {
        let (mut e, table) = self.of_object(table);
        let more = e.more_mut();
        (more.table, more.constraint) = (
            Some(table),
            Some(crate::schemas::plain(constraint).to_string()),
        );
        e
    }

    /// The same error, of `column` of table `table`.
    pub fn of_column(self, table: &str, column: &str) -> Self {
        let (mut e, table) = self.of_object(table);
        let more = e.more_mut();
        (more.table, more.column) = (Some(table), Some(column.to_string()));
        e
    }

    /// The same error, of type `name` (and a constraint of it).
    pub fn of_type(self, name: &str, constraint: Option<&str>) -> Self {
        let (mut e, name) = self.of_object(name);
        let more = e.more_mut();
        (more.datatype, more.constraint) = (Some(name), constraint.map(str::to_string));
        e
    }

    /// An error of any SQLSTATE, `XX000` if `code` is none.
    pub fn with_state(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: state(code).unwrap_or("XX000"),
            message: message.into(),
            hint: None,
            more: None,
        }
    }
}

/// How many SQLSTATEs of its users' own a process keeps.
const MAX_STATES: usize = 4096;

/// `code`, five digits and capitals, kept for as long as the process runs
/// (`None`: it is not so, or too many are).
pub fn state(code: &str) -> Option<&'static str> {
    use std::collections::HashSet;
    use std::sync::{Mutex, PoisonError};
    static OWN: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let fits = code.len() == 5
        && code
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase());
    if !fits {
        return None;
    }
    if let Some((c, _)) = crate::conditions::ALL.iter().find(|(c, _)| *c == code) {
        return Some(c);
    }
    let mut own = OWN.lock().unwrap_or_else(PoisonError::into_inner);
    let own = own.get_or_insert_default();
    if let Some(c) = own.get(code) {
        return Some(c);
    }
    if own.len() >= MAX_STATES {
        return None;
    }
    let kept: &'static str = Box::leak(code.to_string().into_boxed_str());
    own.insert(kept);
    Some(kept)
}

/// The result type of the SQL layer.
pub type Result<T> = std::result::Result<T, Error>;

macro_rules! codes {
    ($($fn:ident => $code:literal),* $(,)?) => {
        impl Error {
            $(
                #[doc = concat!("An error with SQLSTATE ", $code, ".")]
                pub fn $fn(message: impl Into<String>) -> Self {
                    Self {
                        code: $code,
                        message: crate::schemas::for_people(message.into()),
                        hint: None,
                        more: None,
                    }
                }
            )*
        }
    };
}

codes! {
    syntax => "42601",
    undefined_table => "42P01",
    undefined_parameter => "42P02",
    undefined_column => "42703",
    undefined_function => "42883",
    ambiguous_function => "42725",
    duplicate_function => "42723",
    invalid_function_definition => "42P13",
    triggered_data_change => "27000",
    reading_not_permitted => "2F004",
    undefined_object => "42704",
    undefined_prepared => "26000",
    duplicate_prepared => "42P05",
    duplicate_table => "42P07",
    duplicate_column => "42701",
    duplicate_object => "42710",
    ambiguous_column => "42702",
    ambiguous_alias => "42P09",
    invalid_column_reference => "42P10",
    invalid_recursion => "42P19",
    duplicate_alias => "42712",
    grouping => "42803",
    windowing => "42P20",
    null_value => "22004",
    invalid_window_size => "22013",
    invalid_ntile => "22014",
    invalid_nth_value => "22016",
    type_mismatch => "42804",
    wrong_object_type => "42809",
    cannot_coerce => "42846",
    invalid_text => "22P02",
    untranslatable => "22P05",
    not_in_repertoire => "22021",
    datetime_format => "22007",
    datetime_overflow => "22008",
    out_of_range => "22003",
    data_exception => "22000",
    division_by_zero => "22012",
    invalid_argument_for_log => "2201E",
    string_too_long => "22001",
    not_null_violation => "23502",
    unique_violation => "23505",
    check_violation => "23514",
    foreign_key_violation => "23503",
    invalid_foreign_key => "42830",
    invalid_object_definition => "42P17",
    invalid_table_definition => "42P16",
    dependent_objects => "2BP01",
    cardinality => "21000",
    serialization => "40001",
    completion_unknown => "40003",
    in_failed_txn => "25P02",
    active_txn => "25001",
    no_active_txn => "25P01",
    invalid_savepoint => "3B001",
    sequence_limit => "2200H",
    read_only => "25006",
    feature => "0A000",
    bad_copy_format => "22P04",
    insufficient_privilege => "42501",
    invalid_schema => "3F000",
    invalid_regex => "2201B",
    invalid_escape => "22025",
    invalid_width_bucket => "2201G",
    invalid_tablesample => "2202H",
    invalid_tablesample_repeat => "2202G",
    invalid_parameter => "22023",
    substring => "22011",
    array_subscript => "2202E",
    object_in_use => "55006",
    prerequisite => "55000",
    query_canceled => "57014",
    admin_shutdown => "57P01",
    program_limit => "54000",
    check_option => "44000",
    statement_too_complex => "54001",
    configuration_limit => "53400",
    too_many_connections => "53300",
    cant_change => "55P02",
    lock_not_available => "55P03",
    deadlock_detected => "40P01",
    out_of_memory => "53200",
    invalid_grant => "0LP01",
    invalid_authorization => "28000",
    undefined_database => "3D000",
    duplicate_database => "42P04",
    invalid_name => "42602",
    reserved_name => "42939",
    duplicate_schema => "42P06",
    snapshot_too_old => "72000",
    sync_conflict => "23N01",
    internal => "XX000",
    io => "58030",
    disk_full => "53100",
    generated_always => "428C9",
    json_duplicate_key => "22030",
    json_datetime => "22031",
    json_subscript => "22033",
    json_more_than_one_item => "22034",
    json_no_item => "22035",
    json_non_numeric => "22036",
    json_singleton_required => "22038",
    json_array_not_found => "22039",
    json_member_not_found => "2203A",
    json_number_not_found => "2203B",
    json_object_not_found => "2203C",
    json_scalar_required => "2203F",
    json_cannot_cast => "2203G",
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for Error {}

impl From<nucleus_kv::Error> for Error {
    fn from(e: nucleus_kv::Error) -> Self {
        match e {
            nucleus_kv::Error::Conflict { .. } => {
                Error::serialization("could not serialize access due to concurrent update")
            }
            nucleus_kv::Error::SnapshotTooOld => Error::snapshot_too_old("snapshot too old"),
            nucleus_kv::Error::ReadOnly => {
                Error::read_only("cannot execute this in a read-only transaction")
            }
            nucleus_kv::Error::KeyTooLarge(n) => {
                Error::out_of_range(format!("index row of {n} bytes is too large"))
            }
            nucleus_kv::Error::OutcomeUnknown => Error::completion_unknown(
                "the commit waited for its replicas when this server stopped taking writes: whether it survives is unknown",
            )
            .with_hint("read it back on the primary"),
            e if e.is_no_space() => Error::disk_full(e.to_string()),
            nucleus_kv::Error::Storage(e) => Error::io(e.to_string()),
        }
    }
}
