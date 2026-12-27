// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! ODBC, as Microsoft's ODBC Programmer's Reference describes it: the part
//! of its driver manager's functions the bridge calls.  The only `unsafe`
//! code there is; what it offers is safe to call.
//!
//! The driver manager is loaded as the program runs (`odbc32.dll`,
//! unixODBC's `libodbc`), so the bridge is built without it.

#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_void};
use std::ptr::{null, null_mut};

type Handle = *mut c_void;

const SUCCESS: i16 = 0;
const WITH_INFO: i16 = 1;
const NO_DATA: i16 = 100;
const NTS: i32 = -3;
const NULL_DATA: isize = -1;
const NO_TOTAL: isize = -4;

const ENV: i16 = 1;
const DBC: i16 = 2;
const STMT: i16 = 3;

const C_CHAR: i16 = 1;
const C_LONG: i16 = 4;
const C_DOUBLE: i16 = 8;
const C_WCHAR: i16 = -8;
const C_BINARY: i16 = -2;
const C_DATE: i16 = 91;
const C_TIME: i16 = 92;
const C_TIMESTAMP: i16 = 93;

/// Longest value read.
const LONGEST: usize = 128 << 20;

macro_rules! functions {
    ($($field:ident $name:literal ($($t:ty),*);)*) => {
        struct Functions { $($field: unsafe extern "system" fn($($t),*) -> i16,)* }
        impl Functions {
            fn of(library: &Library) -> Result<Functions, String> {
                Ok(Functions { $($field: {
                    let f = library.symbol($name)?;
                    // SAFETY: the function of that name has these
                    // parameters by ODBC's reference; `f` is not null.
                    unsafe { std::mem::transmute::<Handle, unsafe extern "system" fn($($t),*) -> i16>(f) }
                },)* })
            }
        }
    };
}

functions! {
    alloc "SQLAllocHandle" (i16, Handle, *mut Handle);
    free "SQLFreeHandle" (i16, Handle);
    set_env "SQLSetEnvAttr" (Handle, i32, *mut c_void, i32);
    connect "SQLDriverConnectW" (Handle, Handle, *const u16, i16, *mut u16, i16, *mut i16, u16);
    disconnect "SQLDisconnect" (Handle);
    info "SQLGetInfoW" (Handle, u16, *mut c_void, i16, *mut i16);
    set_connection "SQLSetConnectAttrW" (Handle, i32, *mut c_void, i32);
    end "SQLEndTran" (i16, Handle, i16);
    set_statement "SQLSetStmtAttrW" (Handle, i32, *mut c_void, i32);
    prepare "SQLPrepareW" (Handle, *const u16, i32);
    bind "SQLBindParameter" (Handle, u16, i16, i16, i16, usize, i16, *mut c_void, isize, *mut isize);
    execute "SQLExecute" (Handle);
    direct "SQLExecDirectW" (Handle, *const u16, i32);
    width "SQLNumResultCols" (Handle, *mut i16);
    describe "SQLDescribeColW" (Handle, u16, *mut u16, i16, *mut i16, *mut i16, *mut usize, *mut i16, *mut i16);
    fetch "SQLFetch" (Handle);
    data "SQLGetData" (Handle, u16, i16, *mut c_void, isize, *mut isize);
    count "SQLRowCount" (Handle, *mut isize);
    diagnosis "SQLGetDiagRecW" (i16, Handle, i16, *mut u16, *mut i32, *mut u16, i16, *mut i16);
    columns "SQLColumnsW" (Handle, *const u16, i16, *const u16, i16, *const u16, i16, *const u16, i16);
}

/// A library loaded, and never let go of.
struct Library(Handle);

#[cfg(unix)]
mod system {
    use super::*;
    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: std::ffi::c_int) -> Handle;
        fn dlsym(library: Handle, name: *const c_char) -> Handle;
    }
    pub fn open(name: &CString) -> Handle {
        // SAFETY: `name` ends in a NUL.  (RTLD_NOW is 2 on every system
        // here.)
        unsafe { dlopen(name.as_ptr(), 2) }
    }
    pub fn symbol(library: Handle, name: &CString) -> Handle {
        // SAFETY: `library` is one `open` gave, `name` ends in a NUL.
        unsafe { dlsym(library, name.as_ptr()) }
    }
}

#[cfg(windows)]
mod system {
    use super::*;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExA(name: *const c_char, file: Handle, flags: u32) -> Handle;
        fn GetProcAddress(library: Handle, name: *const c_char) -> Handle;
    }
    pub fn open(name: &CString) -> Handle {
        // From the system's folder alone (LOAD_LIBRARY_SEARCH_SYSTEM32),
        // where the driver manager is: not one lying about.
        let flags = if name.as_bytes().contains(&b'\\') {
            0
        } else {
            0x800
        };
        // SAFETY: `name` ends in a NUL.
        unsafe { LoadLibraryExA(name.as_ptr(), null_mut(), flags) }
    }
    pub fn symbol(library: Handle, name: &CString) -> Handle {
        // SAFETY: `library` is one `open` gave, `name` ends in a NUL.
        unsafe { GetProcAddress(library, name.as_ptr()) }
    }
}

/// Where the driver manager is looked for.
const MANAGERS: &[&str] = if cfg!(windows) {
    &["odbc32.dll"]
} else if cfg!(target_os = "macos") {
    &[
        "/opt/homebrew/lib/libodbc.2.dylib",
        "/usr/local/lib/libodbc.2.dylib",
        "libodbc.2.dylib",
    ]
} else {
    &["libodbc.so.2", "libodbc.so.1", "libodbc.so"]
};

impl Library {
    fn open(own: Option<&str>) -> Result<Library, String> {
        let names = own.map_or(MANAGERS.to_vec(), |n| vec![n]);
        (names.iter())
            .filter_map(|n| CString::new(*n).ok())
            .map(|n| system::open(&n))
            .find(|h| !h.is_null())
            .map(Library)
            .ok_or_else(|| {
                format!(
                    "no ODBC driver manager ({}): install unixODBC, or name it in the \
                     configuration (driver-manager = …)",
                    names.join(", ")
                )
            })
    }

    fn symbol(&self, name: &str) -> Result<Handle, String> {
        let c = CString::new(name).map_err(|e| e.to_string())?;
        let f = system::symbol(self.0, &c);
        (!f.is_null())
            .then_some(f)
            .ok_or_else(|| format!("the ODBC driver manager has no {name}"))
    }
}

/// What the driver says went wrong.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Failure {
    /// SQLSTATE.
    pub state: String,
    /// The system's own number.
    pub number: i32,
    /// Its words.
    pub message: String,
}

impl Failure {
    /// The bridge's own.
    pub fn own(state: &str, message: impl Into<String>) -> Failure {
        Failure {
            state: state.into(),
            number: 0,
            message: message.into(),
        }
    }
}

type Result<T, E = Failure> = std::result::Result<T, E>;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// A constant to bind.
#[derive(Clone, Debug, PartialEq)]
pub enum Constant {
    /// A whole number of 32 bits.
    Int(i32),
    /// Digits: all of them, and those after the point.
    Decimal(String, usize, i16),
    /// A floating-point number.
    Float(f64),
    /// A text.
    Text(String),
    /// Bytes.
    Bytes(Vec<u8>),
    /// Year, month, day.
    Date(i16, u16, u16),
    /// Hour, minute, second.
    Time(u16, u16, u16),
    /// The two, and nanoseconds.
    Timestamp([i16; 6], u32),
}

#[repr(C)]
struct Day(i16, u16, u16);
#[repr(C)]
struct Clock(u16, u16, u16);
#[repr(C)]
struct Stamp(i16, u16, u16, u16, u16, u16, u32);

/// A parameter's memory, there until the statement has run.
enum Bound {
    Int(Box<i32>),
    Chars(Vec<u8>),
    Float(Box<f64>),
    Wide(Vec<u16>),
    Date(Box<Day>),
    Time(Box<Clock>),
    Stamp(Box<Stamp>),
}

/// What a value is read as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum As {
    /// A text.
    Text,
    /// Bytes.
    Bytes,
    /// A floating-point number.
    Float,
}

/// A value read.
#[derive(Clone, Debug, PartialEq)]
pub enum Read {
    /// None.
    Null,
    /// A text.
    Text(String),
    /// Bytes.
    Bytes(Vec<u8>),
    /// A number.
    Float(f64),
}

/// A connection, and its one statement.
pub struct Connection {
    f: Functions,
    env: Handle,
    dbc: Handle,
    stmt: Handle,
    connected: bool,
    /// The columns of the rows on their way.
    reads: Vec<As>,
}

impl Connection {
    /// Connects by `string` (ODBC's connection string).
    pub fn open(manager: Option<&str>, string: &str, wait_seconds: u32) -> Result<Connection> {
        let f = Library::open(manager)
            .and_then(|l| Functions::of(&l))
            .map_err(|e| Failure::own("IM003", e))?;
        let mut c = Connection {
            f,
            env: null_mut(),
            dbc: null_mut(),
            stmt: null_mut(),
            connected: false,
            reads: Vec::new(),
        };
        // SAFETY: each handle is allocated from the one before it, into
        // fields that live as long as `c`; attribute 200 (the ODBC version)
        // and 103 (the login's time) take whole numbers.
        unsafe {
            if !ok((c.f.alloc)(ENV, null_mut(), &mut c.env)) {
                return Err(Failure::own(
                    "HY001",
                    "the driver manager gives no environment",
                ));
            }
            let r = (c.f.set_env)(c.env, 200, 3 as _, 0);
            c.check(r, ENV)?;
            let r = (c.f.alloc)(DBC, c.env, &mut c.dbc);
            c.check(r, ENV)?;
            // (Not every driver has it.)
            (c.f.set_connection)(c.dbc, 103, wait_seconds as usize as _, 0);
            let s = wide(string);
            // (0: it asks nobody on a screen.)
            let r = (c.f.connect)(
                c.dbc,
                null_mut(),
                s.as_ptr(),
                NTS as i16,
                null_mut(),
                0,
                null_mut(),
                0,
            );
            c.check(r, DBC)?;
            c.connected = true;
            let r = (c.f.alloc)(STMT, c.dbc, &mut c.stmt);
            c.check(r, DBC)?;
        }
        Ok(c)
    }

    fn check(&self, r: i16, of: i16) -> Result<i16> {
        if ok(r) || r == NO_DATA {
            return Ok(r);
        }
        let h = match of {
            ENV => self.env,
            DBC => self.dbc,
            _ => self.stmt,
        };
        let (mut state, mut number, mut text) = ([0u16; 6], 0i32, vec![0u16; 2048]);
        let mut out = Failure::own("HY000", "");
        for i in 1..=4 {
            let mut n = 0i16;
            // SAFETY: the buffers are as long as said (the text's in
            // characters), `h` is a handle of the kind `of`.
            let r = unsafe {
                (self.f.diagnosis)(
                    of,
                    h,
                    i,
                    state.as_mut_ptr(),
                    &mut number,
                    text.as_mut_ptr(),
                    text.len() as i16,
                    &mut n,
                )
            };
            if !ok(r) {
                break;
            }
            let said = &text[..(n.max(0) as usize).min(text.len() - 1)];
            let said = String::from_utf16_lossy(said);
            if i == 1 {
                out = Failure {
                    state: String::from_utf16_lossy(&state[..5]),
                    number,
                    message: said,
                };
            } else {
                out.message = format!("{}; {said}", out.message);
            }
        }
        if out.message.is_empty() {
            out.message = "the driver failed, and does not say why".into();
        }
        Err(out)
    }

    /// Something the driver says of the system, a text: 17 its name, 18
    /// its release, 29 the quote of names.
    pub fn says(&self, what: u16) -> String {
        let mut b = vec![0u16; 256];
        let mut n = 0i16;
        // SAFETY: the length given is the buffer's, in bytes.
        let r = unsafe {
            (self.f.info)(
                self.dbc,
                what,
                b.as_mut_ptr().cast(),
                (b.len() * 2) as i16,
                &mut n,
            )
        };
        if !ok(r) {
            return String::new();
        }
        let n = b.iter().position(|c| *c == 0).unwrap_or(0);
        String::from_utf16_lossy(&b[..n])
    }

    /// Whether it has transactions; then none commits by itself from here
    /// on.
    pub fn transactions(&self) -> Result<bool> {
        let mut n = 0u16;
        // SAFETY: 46 (SQL_TXN_CAPABLE) is a number of 16 bits; 102
        // (SQL_ATTR_AUTOCOMMIT) takes a whole number.
        unsafe {
            let r = (self.f.info)(self.dbc, 46, (&raw mut n).cast(), 2, null_mut());
            if !ok(r) || n == 0 {
                return Ok(false);
            }
            let r = (self.f.set_connection)(self.dbc, 102, null_mut(), 0);
            self.check(r, DBC)?;
        }
        Ok(true)
    }

    /// Ends the transaction.
    pub fn end(&mut self, commit: bool) -> Result<()> {
        self.close()?;
        // SAFETY: the connection's handle.
        let r = unsafe { (self.f.end)(DBC, self.dbc, i16::from(!commit)) };
        self.check(r, DBC).map(|_| ())
    }

    /// The statement as new: its rows, its parameters let go of.
    pub fn close(&mut self) -> Result<()> {
        self.reads.clear();
        // SAFETY: the statement's handle, not used after it is freed: a
        // new one takes its place, or none.
        unsafe {
            if !self.stmt.is_null() {
                (self.f.free)(STMT, self.stmt);
                self.stmt = null_mut();
            }
            let r = (self.f.alloc)(STMT, self.dbc, &mut self.stmt);
            self.check(r, DBC).map(|_| ())
        }
    }

    /// Runs `sql`, a constant for each `?`; the rows it changed, or the
    /// rows to [`fetch`](Self::fetch), `most` of them at most.
    pub fn run(&mut self, sql: &str, constants: &[Constant], most: Option<u64>) -> Result<u64> {
        self.close()?;
        let s = wide(sql);
        if let Some(n) = most {
            // SAFETY: 1 (SQL_ATTR_MAX_ROWS) takes a whole number.  (A
            // driver may not have it: no more rows are fetched anyway.)
            unsafe { (self.f.set_statement)(self.stmt, 1, n as usize as _, 0) };
        }
        let mut bound: Vec<Bound> = constants.iter().map(bound).collect();
        let mut lengths: Vec<isize> = vec![NTS as isize; constants.len()];
        // SAFETY: `s` ends in a NUL; the parameters' memory (`bound`, each
        // in a box or a vector of its own, and `lengths`, not grown) stays
        // where it is until the statement has run, and `close` ends what
        // the statement knows of it before it runs again.
        let r = unsafe {
            if constants.is_empty() {
                (self.f.direct)(self.stmt, s.as_ptr(), NTS)
            } else {
                let r = (self.f.prepare)(self.stmt, s.as_ptr(), NTS);
                self.check(r, STMT)?;
                for (i, c) in constants.iter().enumerate() {
                    let (c_type, sql_type, size, digits) = types(c);
                    let (at, bytes): (Handle, usize) = match &mut bound[i] {
                        Bound::Int(b) => ((&raw mut **b).cast(), 4),
                        Bound::Float(b) => ((&raw mut **b).cast(), 8),
                        Bound::Chars(b) => (b.as_mut_ptr().cast(), b.len()),
                        Bound::Wide(b) => (b.as_mut_ptr().cast(), b.len() * 2),
                        Bound::Date(b) => ((&raw mut **b).cast(), size_of::<Day>()),
                        Bound::Time(b) => ((&raw mut **b).cast(), size_of::<Clock>()),
                        Bound::Stamp(b) => ((&raw mut **b).cast(), size_of::<Stamp>()),
                    };
                    lengths[i] = match c {
                        Constant::Text(_) => bytes as isize - 2,
                        Constant::Decimal(..) => bytes as isize - 1,
                        _ => bytes as isize,
                    };
                    let r = (self.f.bind)(
                        self.stmt,
                        (i + 1) as u16,
                        1,
                        c_type,
                        sql_type,
                        size,
                        digits,
                        at,
                        bytes as isize,
                        &mut lengths[i],
                    );
                    self.check(r, STMT)?;
                }
                (self.f.execute)(self.stmt)
            }
        };
        let r = self.check(r, STMT);
        drop(bound);
        // (NO_DATA: an UPDATE that found no row.)
        if r? == NO_DATA {
            return Ok(0);
        }
        self.described()?;
        if !self.reads.is_empty() {
            return Ok(0);
        }
        let mut n = 0isize;
        // SAFETY: the statement's handle, a number of its own.
        let r = unsafe { (self.f.count)(self.stmt, &mut n) };
        self.check(r, STMT)?;
        Ok(n.max(0) as u64)
    }

    /// The columns of the tables of a name, of a schema, or all.
    pub fn columns(&mut self, schema: Option<&str>, table: Option<&str>) -> Result<()> {
        self.close()?;
        // (The two are patterns: `_` is any character, but for an escape.)
        let escape = self.says(14);
        let pattern = |s: &str| {
            let mut s = s.to_string();
            if !escape.is_empty() {
                for c in [escape.as_str(), "_", "%"] {
                    s = s.replace(c, &format!("{escape}{c}"));
                }
            }
            wide(&s)
        };
        let (s, t) = (schema.map(pattern), table.map(pattern));
        let at = |s: &Option<Vec<u16>>| s.as_ref().map_or(null(), |s| s.as_ptr());
        // SAFETY: each name ends in a NUL, or is none.
        let r = unsafe {
            (self.f.columns)(
                self.stmt,
                null(),
                0,
                at(&s),
                NTS as i16,
                at(&t),
                NTS as i16,
                null(),
                0,
            )
        };
        self.check(r, STMT)?;
        self.described()
    }

    fn described(&mut self) -> Result<()> {
        let mut n = 0i16;
        // SAFETY: the statement's handle, a number of its own.
        let r = unsafe { (self.f.width)(self.stmt, &mut n) };
        self.check(r, STMT)?;
        self.reads.clear();
        for i in 1..=n.max(0) as u16 {
            let (mut kind, mut size) = (0i16, 0usize);
            let (mut a, mut b, mut c) = (0i16, 0i16, 0i16);
            let mut name = [0u16; 2];
            // SAFETY: the name's buffer is as long as said; the numbers
            // are locals.
            let r = unsafe {
                (self.f.describe)(
                    self.stmt,
                    i,
                    name.as_mut_ptr(),
                    2,
                    &mut a,
                    &mut kind,
                    &mut size,
                    &mut b,
                    &mut c,
                )
            };
            self.check(r, STMT)?;
            self.reads.push(match kind {
                -4..=-2 => As::Bytes,
                6..=8 => As::Float,
                _ => As::Text,
            });
        }
        Ok(())
    }

    /// How many values a row has.
    pub fn width(&self) -> usize {
        self.reads.len()
    }

    /// The next row; `None` after the last.
    pub fn fetch(&mut self) -> Result<Option<Vec<Read>>> {
        if self.reads.is_empty() {
            return Ok(None);
        }
        // SAFETY: the statement's handle, rows on their way.
        let r = unsafe { (self.f.fetch)(self.stmt) };
        if self.check(r, STMT)? == NO_DATA {
            return Ok(None);
        }
        (0..self.reads.len())
            .map(|i| self.value(i as u16 + 1, self.reads[i]))
            .collect::<Result<_>>()
            .map(Some)
    }

    fn value(&self, i: u16, read: As) -> Result<Read> {
        if read == As::Float {
            let (mut f, mut n) = (0f64, 0isize);
            // SAFETY: a number of 8 bytes, as its type says.
            let r =
                unsafe { (self.f.data)(self.stmt, i, C_DOUBLE, (&raw mut f).cast(), 8, &mut n) };
            self.check(r, STMT)?;
            return Ok(if n == NULL_DATA {
                Read::Null
            } else {
                Read::Float(f)
            });
        }
        // In units of the type: characters of 16 bits, or bytes; the last
        // of a text's parts ends in a NUL each time.
        let (kind, unit) = match read {
            As::Bytes => (C_BINARY, 1),
            _ => (C_WCHAR, 2),
        };
        let mut out: Vec<u8> = Vec::new();
        let mut part = vec![0u16; 2048];
        loop {
            let room = part.len() * 2;
            let mut n = 0isize;
            // SAFETY: the buffer is `room` bytes.
            let r = unsafe {
                (self.f.data)(
                    self.stmt,
                    i,
                    kind,
                    part.as_mut_ptr().cast(),
                    room as isize,
                    &mut n,
                )
            };
            if self.check(r, STMT)? == NO_DATA {
                break;
            }
            if n == NULL_DATA {
                return Ok(Read::Null);
            }
            let most = if unit == 2 { room - 2 } else { room };
            let more = n == NO_TOTAL || n < 0 || n as usize > most;
            let got = if more { most } else { n as usize };
            out.extend(part.iter().flat_map(|u| u.to_ne_bytes()).take(got));
            if out.len() > LONGEST {
                return Err(Failure::own("54000", "a value longer than 128 MB"));
            }
            if !more || r == SUCCESS {
                break;
            }
            // (What is left is known: read at once.)
            if n > 0 {
                let left = (n as usize - most).min(LONGEST);
                part.resize((left / 2 + 2).max(2048), 0);
            }
        }
        Ok(match read {
            As::Bytes => Read::Bytes(out),
            _ => {
                let (units, _) = out.as_chunks::<2>();
                let units: Vec<u16> = units.iter().map(|u| u16::from_ne_bytes(*u)).collect();
                Read::Text(
                    String::from_utf16(&units)
                        .map_err(|_| Failure::own("22021", "a text that is none"))?,
                )
            }
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: each handle was allocated here and is freed once, the
        // inner ones first.  What is not committed is rolled back.
        unsafe {
            if !self.stmt.is_null() {
                (self.f.free)(STMT, self.stmt);
            }
            if self.connected {
                (self.f.end)(DBC, self.dbc, 1);
                (self.f.disconnect)(self.dbc);
            }
            if !self.dbc.is_null() {
                (self.f.free)(DBC, self.dbc);
            }
            if !self.env.is_null() {
                (self.f.free)(ENV, self.env);
            }
        }
    }
}

fn ok(r: i16) -> bool {
    matches!(r, SUCCESS | WITH_INFO)
}

fn bound(c: &Constant) -> Bound {
    match c {
        Constant::Int(n) => Bound::Int(Box::new(*n)),
        Constant::Decimal(s, ..) => Bound::Chars(s.bytes().chain([0]).collect()),
        Constant::Float(f) => Bound::Float(Box::new(*f)),
        Constant::Text(s) => Bound::Wide(wide(s)),
        // (Never empty: a buffer of none has no address.)
        Constant::Bytes(b) => {
            let mut b = b.clone();
            b.reserve(1);
            Bound::Chars(b)
        }
        Constant::Date(y, m, d) => Bound::Date(Box::new(Day(*y, *m, *d))),
        Constant::Time(h, m, s) => Bound::Time(Box::new(Clock(*h, *m, *s))),
        Constant::Timestamp([y, mo, d, h, mi, s], ns) => Bound::Stamp(Box::new(Stamp(
            *y, *mo as u16, *d as u16, *h as u16, *mi as u16, *s as u16, *ns,
        ))),
    }
}

/// A constant's type in memory, in SQL, its size and digits after the
/// point.
fn types(c: &Constant) -> (i16, i16, usize, i16) {
    match c {
        Constant::Int(_) => (C_LONG, 4, 10, 0),
        Constant::Decimal(_, size, digits) => (C_CHAR, 3, *size, *digits),
        Constant::Float(_) => (C_DOUBLE, 8, 15, 0),
        Constant::Text(s) => {
            let n = s.encode_utf16().count().max(1);
            (C_WCHAR, if n > 4000 { -10 } else { -9 }, n, 0)
        }
        Constant::Bytes(b) => (
            C_BINARY,
            if b.len() > 8000 { -4 } else { -3 },
            b.len().max(1),
            0,
        ),
        Constant::Date(..) => (C_DATE, 91, 10, 0),
        Constant::Time(..) => (C_TIME, 92, 8, 0),
        Constant::Timestamp(_, ns) => match ns {
            0 => (C_TIMESTAMP, 93, 19, 0),
            _ => (C_TIMESTAMP, 93, 26, 6),
        },
    }
}
