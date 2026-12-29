//! The token a check hands out and a removal takes back: which object it saw and what it warned
//! about. It needs no secret, since `--accept` is the consent; it only ties that to what was shown.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use super::fact::Fact;
use super::place::Identity;

const VERSION: &str = "1";

#[derive(Debug, PartialEq, Eq)]
pub struct Token {
    path: String,
    object: Identity,
    /// How much of what, by the digest of what it is about.
    warned: BTreeMap<String, u64>,
}

/// Why a check now does not match the token.
#[derive(Debug, PartialEq, Eq)]
pub enum Mismatch {
    OtherPath,
    OtherObject,
    /// These warnings are new or counted less then.
    NewWarnings(Vec<String>),
}

impl Token {
    pub fn new(path: &Path, object: Identity, facts: &[Fact]) -> Self {
        let warned = facts.iter().filter_map(|fact| fact.warned.as_ref());
        Self {
            path: digest(path.as_os_str().as_encoded_bytes()),
            object,
            warned: warned
                .map(|w| (digest(w.about.as_bytes()), w.count))
                .collect(),
        }
    }

    pub fn encode(&self) -> String {
        let Identity { dev, ino, born } = self.object;
        let mut text = format!("{VERSION}-{}-{dev:x}-{ino:x}-{born:x}", self.path);
        for (about, count) in &self.warned {
            let _ = write!(text, "-{about}.{count:x}");
        }
        text
    }

    pub fn decode(text: &str) -> Option<Self> {
        let number = |text: &str| u64::from_str_radix(text, 16).ok();
        let mut parts = text.split('-');
        if parts.next()? != VERSION {
            return None;
        }
        let path = parts.next()?.to_owned();
        let object = Identity {
            dev: number(parts.next()?)?,
            ino: number(parts.next()?)?,
            born: number(parts.next()?)?,
        };
        let warned = parts
            .map(|part| {
                let (about, count) = part.split_once('.')?;
                Some((about.to_owned(), number(count)?))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            path,
            object,
            warned,
        })
    }

    /// Whether the path still holds the object the user saw, with nothing more to warn about.
    pub fn holds(&self, path: &Path, object: Identity, facts: &[Fact]) -> Result<(), Mismatch> {
        if self.path != digest(path.as_os_str().as_encoded_bytes()) {
            return Err(Mismatch::OtherPath);
        }
        if self.object != object {
            return Err(Mismatch::OtherObject);
        }
        let more = |fact: &&Fact| {
            fact.warned.as_ref().is_some_and(|w| {
                let seen = self.warned.get(&digest(w.about.as_bytes()));
                seen.is_none_or(|seen| w.count > *seen)
            })
        };
        let new: Vec<String> = facts.iter().filter(more).map(|f| f.text.clone()).collect();
        if new.is_empty() {
            Ok(())
        } else {
            Err(Mismatch::NewWarnings(new))
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex()[..16].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBJECT: Identity = Identity {
        dev: 7,
        ino: 99,
        born: 1_700_000_000_000_000_001,
    };

    fn fact(code: &str, subject: &str, count: u64) -> Fact {
        Fact::warn(code, subject, count, format!("{code} {subject} {count}"))
    }

    #[test]
    fn a_token_accepts_what_it_saw_and_less_but_nothing_new() {
        let path = Path::new("/home/me/x");
        let seen = [fact("unpushed", "a", 3), fact("changed", "s d", 20)];
        let token = Token::new(path, OBJECT, &seen).encode();
        let token = Token::decode(&token).expect("a token reads back");
        let holds = |facts: &[Fact]| token.holds(path, OBJECT, facts);
        assert_eq!(holds(&seen), Ok(()));
        assert_eq!(holds(&[fact("unpushed", "a", 2)]), Ok(()));
        assert_eq!(
            holds(&[Fact::info("selected", "new, but no warning")]),
            Ok(())
        );
        for new in [
            fact("unpushed", "a", 4),
            fact("unpushed", "b", 1),
            fact("stashed", "a", 1),
        ] {
            let text = new.text.clone();
            assert_eq!(holds(&[new]), Err(Mismatch::NewWarnings(vec![text])));
        }
        let later = Identity { born: 5, ..OBJECT };
        assert_eq!(token.holds(path, later, &seen), Err(Mismatch::OtherObject));
        let other = Path::new("/home/me/y");
        assert_eq!(token.holds(other, OBJECT, &seen), Err(Mismatch::OtherPath));
    }

    #[test]
    fn anything_else_is_no_token() {
        for text in [
            "",
            "1",
            "2-a-1-1-1",
            "1-a-1-1",
            "1-a-1-1-zz",
            "1-a-1-1-1-b",
            "1-a-1-1-1-b.x",
        ] {
            assert_eq!(Token::decode(text), None, "{text}");
        }
    }
}
