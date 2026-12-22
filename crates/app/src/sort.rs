use std::cmp::Ordering;

use drive_core::Entry;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Key {
    #[default]
    Name,
    Modified,
    Size,
    Kind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    pub key: Key,
    pub descending: bool,
}

impl Sort {
    /// Folders first, whatever the order.
    pub fn apply(self, entries: &mut Vec<Entry>) {
        let mut keyed: Vec<_> = entries
            .drain(..)
            .map(|e| (e.name.to_lowercase(), extension(&e), e))
            .collect();
        keyed.sort_by(|(name_a, ext_a, a), (name_b, ext_b, b)| {
            let by_name = || natural(name_a, name_b).then_with(|| a.name.cmp(&b.name));
            let order = match self.key {
                Key::Name => by_name(),
                Key::Modified => a.modified.cmp(&b.modified).then_with(by_name),
                Key::Size => a.size.cmp(&b.size).then_with(by_name),
                Key::Kind => ext_a.cmp(ext_b).then_with(by_name),
            };
            let order = if self.descending {
                order.reverse()
            } else {
                order
            };
            b.is_dir().cmp(&a.is_dir()).then(order)
        });
        entries.extend(keyed.into_iter().map(|(_, _, e)| e));
    }
}

/// The lowercase extension, or nothing for folders and names without one.
pub fn extension(e: &Entry) -> String {
    match e.name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !e.is_dir() => ext.to_lowercase(),
        _ => String::new(),
    }
}

/// Compares runs of digits by value, so that `file 9` comes before `file 10`.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (da, db) = (digits(a), digits(b));
        if da > 0 && db > 0 {
            let (na, nb) = (
                a[..da].trim_start_matches('0'),
                b[..db].trim_start_matches('0'),
            );
            // More digits is a larger number, of any length.
            let order = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if order.is_ne() {
                return order;
            }
            (a, b) = (&a[da..], &b[db..]);
            continue;
        }
        let (mut ca, mut cb) = (a.chars(), b.chars());
        match (ca.next(), cb.next()) {
            (Some(x), Some(y)) if x == y => (a, b) = (ca.as_str(), cb.as_str()),
            (x, y) => return x.cmp(&y),
        }
    }
}

#[cfg(test)]
mod tests {
    use drive_core::Kind;

    use super::*;

    #[test]
    fn sorts_folders_first_and_numbers_by_value() {
        let file = |name: &str, size| {
            let mut e = Entry::new(name, name, Kind::File);
            e.size = Some(size);
            e
        };
        let mut all = vec![
            file("file 10.txt", 1),
            file("File 9.txt", 3),
            file("a.zip", 2),
            Entry::new("z", "z", Kind::Folder),
        ];
        let mut order = |key, descending| {
            Sort { key, descending }.apply(&mut all);
            all.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(
            order(Key::Name, false),
            ["z", "a.zip", "File 9.txt", "file 10.txt"]
        );
        assert_eq!(
            order(Key::Name, true),
            ["z", "file 10.txt", "File 9.txt", "a.zip"]
        );
        assert_eq!(
            order(Key::Size, true),
            ["z", "File 9.txt", "a.zip", "file 10.txt"]
        );
        assert_eq!(
            order(Key::Kind, false),
            ["z", "File 9.txt", "file 10.txt", "a.zip"]
        );
    }
}
