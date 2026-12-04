//! Edits through the secret mark a read shows, so each hidden value stays in the file.

use crate::edit_match::{Miss, Replaced};
use kernel::redact::MARK;

type Matcher = fn(&str, &str, &str, bool) -> Result<Replaced, Miss>;

/// Stands for the n-th hidden value while matching; files never hold these private-use characters.
fn token(n: usize) -> String {
    format!("\u{E000}{n}\u{E001}")
}

/// `old`'s marks, in order, as the hidden values starting at the `first`.
fn filled(text: &str, first: usize) -> String {
    let mut out = String::new();
    for (n, piece) in text.split(MARK).enumerate() {
        if n > 0 {
            out.push_str(&token(first + n - 1));
        }
        out.push_str(piece);
    }
    out
}

/// `old` matched against the file as the model read it; marks kept in `new` keep their values.
pub(crate) fn replace(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    matcher: Matcher,
) -> Result<Replaced, Miss> {
    let spans = kernel::egress::hidden(content);
    let marks = old.matches(MARK).count();
    if spans.len() < marks || content.contains(['\u{E000}', '\u{E001}']) {
        return Err(Miss::NotFound);
    }
    let kept = new.matches(MARK).count();
    if kept != 0 && kept != marks {
        return Err(Miss::Mark);
    }
    let mut masked = String::with_capacity(content.len());
    let mut at = 0;
    for (n, span) in spans.iter().enumerate() {
        masked.push_str(&content[at..span.start]);
        masked.push_str(&token(n));
        at = span.end;
    }
    masked.push_str(&content[at..]);
    // Hidden values are distinct places, so at most one run of them fits `old`.
    let mut found = None;
    for first in 0..=spans.len() - marks {
        let new = if kept == 0 {
            new.to_owned()
        } else {
            filled(new, first)
        };
        match matcher(&masked, &filled(old, first), &new, replace_all) {
            Err(Miss::NotFound) => continue,
            Ok(done) if done.count == 0 => {
                found.get_or_insert(done);
            }
            done => {
                found = Some(done?);
                break;
            }
        }
    }
    let mut done = found.ok_or(Miss::NotFound)?;
    for (n, span) in spans.iter().enumerate() {
        done.text = done.text.replace(&token(n), &content[span.clone()]);
    }
    Ok(done)
}

/// Whether `after` would hold the mark in place of a secret `before` hides.
pub(crate) fn written(before: &str, after: &str) -> bool {
    after.matches(MARK).count() > before.matches(MARK).count()
        && !kernel::egress::hidden(before).is_empty()
}

pub(crate) fn edit_refused(path: &str) -> String {
    format!(
        "new_string puts {MARK} into {path}, which holds a hidden secret there. The mark only \
         stands for its value: copy each mark from old_string into new_string, in order, to keep \
         the values, or leave the marks out of new_string to replace them."
    )
}

pub(crate) fn write_refused(path: &str) -> String {
    format!(
        "content puts {MARK} into {path}, which holds a hidden secret. The mark only stands for \
         its value: change the lines around it with `edit`, which keeps the value, or write a \
         placeholder in its place."
    )
}
