// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The little of DNS's messages (RFC 1035 §4) that this needs: questions
//! and pointer records read, records written.  What is read is anybody's:
//! every length is checked, and a name's pointers only go backwards.

/// Record types.
pub const A: u16 = 1;
/// A pointer to another name.
pub const PTR: u16 = 12;
/// Strings.
pub const TXT: u16 = 16;
/// Where a service is.
pub const SRV: u16 = 33;
/// Which types a name has (here: which it has not).
pub const NSEC: u16 = 47;
/// Any type, in a question.
pub const ANY: u16 = 255;
const IN: u16 = 1;
/// In a question: an answer to the asker alone would do.  In a record:
/// what was known of the name before is to be forgotten.
const TOP: u16 = 0x8000;

/// The most questions, and records, looked at in a message.
const MOST: u16 = 64;

/// A name, its labels in lower case.
pub type Name = Vec<Vec<u8>>;

/// `a.b.c` as a name.
pub fn name(s: &str) -> Name {
    s.split('.').map(|l| l.as_bytes().to_vec()).collect()
}

/// A question.
#[derive(Debug, PartialEq, Eq)]
pub struct Question {
    /// What of.
    pub name: Name,
    /// The type asked, or [`ANY`].
    pub ty: u16,
    /// Whether an answer to the asker alone would do.
    pub unicast: bool,
}

/// A message of questions.
#[derive(Debug, PartialEq, Eq)]
pub struct Query {
    /// Its id, sent back to a plain DNS client.
    pub id: u16,
    /// What it asks.
    pub questions: Vec<Question>,
    /// The pointers the asker knows already: owner, target, seconds left.
    pub known: Vec<(Name, Name, u32)>,
}

struct Reader<'a> {
    all: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn u16(&mut self) -> Option<u16> {
        let b = self.all.get(self.at..self.at + 2)?;
        self.at += 2;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from(self.u16()?) << 16 | u32::from(self.u16()?))
    }

    fn name(&mut self) -> Option<Name> {
        let mut out = Name::new();
        let (mut at, mut bytes, mut jumped) = (self.at, 0, false);
        // (A pointer only to before where this part of the name began.)
        let mut before = self.at;
        loop {
            let n = usize::from(*self.all.get(at)?);
            match n {
                0 => {
                    if !jumped {
                        self.at = at + 1;
                    }
                    return Some(out);
                }
                1..=63 => {
                    bytes += n + 1;
                    if bytes > 254 {
                        return None;
                    }
                    out.push(self.all.get(at + 1..at + 1 + n)?.to_ascii_lowercase());
                    at += n + 1;
                }
                0xC0.. => {
                    let to = (n & 0x3F) << 8 | usize::from(*self.all.get(at + 1)?);
                    if to >= before {
                        return None;
                    }
                    if !jumped {
                        self.at = at + 2;
                        jumped = true;
                    }
                    (at, before) = (to, to);
                }
                _ => return None,
            }
        }
    }
}

/// A message's questions; `None`: an answer, or no message.
pub fn query(packet: &[u8]) -> Option<Query> {
    let mut r = Reader { all: packet, at: 0 };
    let (id, flags) = (r.u16()?, r.u16()?);
    let (questions, answers) = (r.u16()?, r.u16()?);
    r.at += 4;
    // A question (QR 0) of the ordinary kind (opcode 0).
    if flags & 0xF800 != 0 || questions > MOST {
        return None;
    }
    let mut out = Query {
        id,
        questions: Vec::new(),
        known: Vec::new(),
    };
    for _ in 0..questions {
        let (name, ty, class) = (r.name()?, r.u16()?, r.u16()?);
        if matches!(class & !TOP, IN | ANY) {
            out.questions.push(Question {
                name,
                ty,
                unicast: class & TOP != 0,
            });
        }
    }
    for _ in 0..answers.min(MOST) {
        // (A record cut short takes nothing from the questions.)
        let Some((owner, ty, _, ttl, len)) =
            (|| Some((r.name()?, r.u16()?, r.u16()?, r.u32()?, r.u16()?)))()
        else {
            break;
        };
        let end = r.at + usize::from(len);
        if ty == PTR
            && let Some(target) = r.name()
        {
            out.known.push((owner, target, ttl));
        }
        r.at = end;
    }
    Some(out)
}

/// A record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Whose.
    pub owner: Name,
    /// Its type.
    pub ty: u16,
    /// Whether it is this responder's alone (not a pointer others have
    /// under the same name).
    pub own: bool,
    /// Its data.
    pub data: Vec<u8>,
}

/// A name's bytes, not shortened.
pub fn encoded(name: &Name) -> Vec<u8> {
    let mut out = Vec::new();
    for l in name {
        out.push(l.len() as u8);
        out.extend_from_slice(l);
    }
    out.push(0);
    out
}

/// A message of `answers`, each good for `ttl` seconds, `more` beside
/// them.  To a plain DNS client (`plain`), its id and question are sent
/// back and nothing is told to be forgotten (RFC 6762 §6.7).
pub fn answer(answers: &[Record], more: &[Record], ttl: u32, plain: Option<&Query>) -> Vec<u8> {
    let questions = plain.map_or(&[][..], |q| &q.questions);
    let mut out = Vec::new();
    for n in [
        plain.map_or(0, |q| q.id),
        // An answer, by who has the say.
        0x8400,
        questions.len() as u16,
        answers.len() as u16,
        0,
        more.len() as u16,
    ] {
        out.extend_from_slice(&n.to_be_bytes());
    }
    for q in questions {
        out.extend_from_slice(&encoded(&q.name));
        out.extend_from_slice(&q.ty.to_be_bytes());
        out.extend_from_slice(&IN.to_be_bytes());
    }
    for r in answers.iter().chain(more) {
        let class = if r.own && plain.is_none() {
            IN | TOP
        } else {
            IN
        };
        out.extend_from_slice(&encoded(&r.owner));
        out.extend_from_slice(&r.ty.to_be_bytes());
        out.extend_from_slice(&class.to_be_bytes());
        out.extend_from_slice(&ttl.to_be_bytes());
        out.extend_from_slice(&(r.data.len() as u16).to_be_bytes());
        out.extend_from_slice(&r.data);
    }
    out
}

/// A message asking for `ty` of `name` (the tests', and whoever looks).
pub fn question(id: u16, name: &Name, ty: u16) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [id, 0, 1, 0, 0, 0] {
        out.extend_from_slice(&n.to_be_bytes());
    }
    out.extend_from_slice(&encoded(name));
    out.extend_from_slice(&ty.to_be_bytes());
    out.extend_from_slice(&IN.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_read() {
        let n = name("_nucleus._tcp.local");
        let q = query(&question(7, &n, PTR)).unwrap();
        assert_eq!((q.id, &q.questions[0].name), (7, &n));
        assert!(!q.questions[0].unicast);
        // In capitals, by a pointer, an answer for the asker alone asked.
        let mut m = question(7, &name("_NUCLEUS._TCP.local"), PTR);
        m[5] = 2;
        m.extend_from_slice(&[1, b'x', 0xC0, 12, 0, 33, 0x80, 1]);
        let q = query(&m).unwrap();
        assert_eq!(q.questions[0].name, n);
        assert_eq!(q.questions[1].name, name("x._nucleus._tcp.local"));
        assert!(q.questions[1].unicast);
    }

    #[test]
    fn what_is_known_already() {
        let (service, one) = (name("_nucleus._tcp.local"), name("a._nucleus._tcp.local"));
        let mut m = question(0, &service, PTR);
        m[7] = 1;
        let r = Record {
            owner: service.clone(),
            ty: PTR,
            own: false,
            data: encoded(&one),
        };
        let a = answer(&[r], &[], 100, None);
        m.extend_from_slice(&a[12..]);
        assert_eq!(query(&m).unwrap().known, [(service, one, 100)]);
        // Cut anywhere: the question at most, never a panic.
        for n in 0..m.len() {
            let _ = query(&m[..n]);
        }
    }

    #[test]
    fn anybodys_bytes() {
        // An answer is no question; a name that points at itself, or on.
        assert_eq!(query(&answer(&[], &[], 1, None)), None);
        for to in [12, 14, 200] {
            let mut m = question(0, &Name::new(), PTR);
            m.splice(12..13, [0xC0, to]);
            assert_eq!(query(&m), None);
        }
        // (A generator of its own: the same bytes at every run.)
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let mut bytes = question(0, &name("_nucleus._tcp.local"), PTR);
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let at = (x >> 16) as usize % bytes.len();
            bytes[at] = x as u8;
            let _ = query(&bytes);
        }
    }
}
