//! Values a run read from the vault, shown as `[secret NAME]` wherever OMAR
//! shows or keeps what agents print: terminal captures and live terminals,
//! run logs and traces, and everything Mission Control serves.
//!
//! A run registers its values when it resolves them and they are forgotten
//! when its registration drops. Literals from `env` lines are not secret
//! (they are in the program's source) and are never registered.
//!
//! Limits: this matches the exact bytes, and the same text JSON-escaped. A
//! value an agent transforms (encodes, splits, reverses) is not recognised,
//! nor one a terminal draws with cursor movements between its characters.
//! Values shorter than `MIN` are not redacted: replacing every `abc` in all
//! output would hide more than it protects.

use std::borrow::Cow;
use std::sync::Mutex;

use zeroize::Zeroizing;

/// Shorter values are left alone; see the module's limits.
pub const MIN: usize = 4;

struct Known {
    /// What replaces it: `[secret NAME]`.
    label: String,
    /// The value, and the value as it appears inside a JSON string.
    forms: Vec<Zeroizing<Vec<u8>>>,
}

struct Active {
    next: u64,
    registrations: Vec<(u64, Vec<Known>)>,
}

static ACTIVE: Mutex<Active> = Mutex::new(Active {
    next: 0,
    registrations: Vec::new(),
});

/// Values redacted until this is dropped.
#[derive(Debug)]
pub struct Registration(u64);

impl Drop for Registration {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        active.registrations.retain(|(id, _)| *id != self.0);
    }
}

/// Redact each `(name, value)` until the registration drops.
pub fn register<'a>(secrets: impl IntoIterator<Item = (&'a str, &'a str)>) -> Registration {
    let known = secrets
        .into_iter()
        .filter(|(_, value)| value.len() >= MIN)
        .map(|(name, value)| {
            let json = serde_json::to_string(value).unwrap_or_default();
            // Never empty: a JSON string is at least its two quotes.
            let escaped = json.as_bytes()[1..json.len() - 1].to_vec();
            let mut forms = vec![Zeroizing::new(value.as_bytes().to_vec())];
            if escaped != value.as_bytes() {
                forms.push(Zeroizing::new(escaped));
            }
            drop(Zeroizing::new(json));
            Known {
                label: format!("[secret {name}]"),
                forms,
            }
        })
        .collect();
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let id = active.next;
    active.next += 1;
    active.registrations.push((id, known));
    Registration(id)
}

/// Every known form and its label, longest first, so a value that contains
/// another is replaced whole.
fn forms() -> Vec<(Zeroizing<Vec<u8>>, String)> {
    forms_of(&ACTIVE.lock().unwrap_or_else(|e| e.into_inner()))
}

fn forms_of(active: &Active) -> Vec<(Zeroizing<Vec<u8>>, String)> {
    let mut forms: Vec<_> = active
        .registrations
        .iter()
        .flat_map(|(_, known)| known.iter())
        .flat_map(|known| {
            known
                .forms
                .iter()
                .map(|form| (form.clone(), known.label.clone()))
        })
        .collect();
    forms.sort_by_key(|(form, _)| std::cmp::Reverse(form.len()));
    forms
}

fn replace(bytes: &[u8], forms: &[(Zeroizing<Vec<u8>>, String)]) -> Option<Vec<u8>> {
    let mut out: Option<Vec<u8>> = None;
    let mut at = 0;
    let mut start = 0;
    while at < bytes.len() {
        match forms.iter().find(|(form, _)| bytes[at..].starts_with(form)) {
            Some((form, label)) => {
                let out = out.get_or_insert_with(Vec::new);
                out.extend_from_slice(&bytes[start..at]);
                out.extend_from_slice(label.as_bytes());
                at += form.len();
                start = at;
            }
            None => at += 1,
        }
    }
    let mut out = out?;
    out.extend_from_slice(&bytes[start..]);
    Some(out)
}

/// `text` with every known value replaced by `[secret NAME]`.
pub fn text(text: &str) -> Cow<'_, str> {
    let forms = forms();
    if forms.is_empty() {
        return Cow::Borrowed(text);
    }
    match replace(text.as_bytes(), &forms) {
        // Values and labels are whole UTF-8 strings, so the result is too.
        Some(out) => Cow::Owned(String::from_utf8_lossy(&out).into_owned()),
        None => Cow::Borrowed(text),
    }
}

/// `text`, redacted, for a panic hook: None if the values stay locked for a
/// second (a panic inside this module holds them), as blocking there could
/// hang the process.
pub fn try_text(text: &str) -> Option<String> {
    let mut attempts = 0;
    let forms = loop {
        match ACTIVE.try_lock() {
            Ok(active) => break forms_of(&active),
            Err(std::sync::TryLockError::Poisoned(active)) => break forms_of(&active.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if attempts < 100 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::sync::TryLockError::WouldBlock) => return None,
        }
    };
    Some(match replace(text.as_bytes(), &forms) {
        Some(out) => String::from_utf8_lossy(&out).into_owned(),
        None => text.to_string(),
    })
}

/// Like `text`, for bytes.
pub fn bytes(bytes: &[u8]) -> Cow<'_, [u8]> {
    let forms = forms();
    match replace(bytes, &forms) {
        Some(out) => Cow::Owned(out),
        None => Cow::Borrowed(bytes),
    }
}

/// Redaction for output that arrives in pieces, such as a live terminal: a
/// value split across two pieces is still caught. What could be the start of
/// a value is held back until the next piece, or `flush`.
#[derive(Default)]
pub struct Stream {
    held: Vec<u8>,
}

impl Stream {
    pub fn push(&mut self, piece: &[u8]) -> Vec<u8> {
        let forms = forms();
        if forms.is_empty() {
            let mut out = std::mem::take(&mut self.held);
            out.extend_from_slice(piece);
            return out;
        }
        let mut all = std::mem::take(&mut self.held);
        all.extend_from_slice(piece);
        let mut out = replace(&all, &forms).unwrap_or(all);
        // The longest tail that is a proper start of some value.
        let keep = (1..out.len().min(forms[0].0.len()))
            .rev()
            .find(|&len| {
                let tail = &out[out.len() - len..];
                forms
                    .iter()
                    .any(|(form, _)| form.len() > len && form.starts_with(tail))
            })
            .unwrap_or(0);
        self.held = out.split_off(out.len() - keep);
        out
    }

    /// Whatever was held back, now that no more is coming for a while.
    pub fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values are process-wide, so each test uses its own.
    #[test]
    fn a_registered_value_is_redacted_until_the_registration_drops() {
        let registration = register([("STRIPE_KEY", "sk_test_redact_one")]);
        assert_eq!(
            text("key=sk_test_redact_one; again sk_test_redact_one"),
            "key=[secret STRIPE_KEY]; again [secret STRIPE_KEY]"
        );
        assert_eq!(text("nothing here"), "nothing here");
        drop(registration);
        assert_eq!(text("key=sk_test_redact_one"), "key=sk_test_redact_one");
    }

    #[test]
    fn the_json_escaped_form_is_redacted_too() {
        let _registration = register([("PEM", "line1\nline2\"quoted\"")]);
        let json = serde_json::json!({"out": "got line1\nline2\"quoted\""}).to_string();
        let redacted = text(&json);
        assert!(!redacted.contains("line1"), "{redacted}");
        assert!(redacted.contains("[secret PEM]"), "{redacted}");
        // Still JSON: the label needs no escaping.
        let value: serde_json::Value = serde_json::from_str(&redacted).unwrap();
        assert_eq!(value["out"], "got [secret PEM]");
    }

    #[test]
    fn short_values_are_left_alone() {
        let _registration = register([("PIN", "q7z")]);
        assert_eq!(text("q7z"), "q7z");
    }

    #[test]
    fn a_value_split_across_pieces_of_a_stream_is_caught() {
        let _registration = register([("TOKEN", "ghp_streamsplit_xyz")]);
        let mut stream = Stream::default();
        let mut out = stream.push(b"echo ghp_stream");
        assert_eq!(out, b"echo ");
        out.extend(stream.push(b"split_xyz done"));
        out.extend(stream.flush());
        assert_eq!(String::from_utf8(out).unwrap(), "echo [secret TOKEN] done");
        // A held start that never completes is released by flush.
        assert_eq!(stream.push(b"x ghp_str"), b"x ");
        assert_eq!(stream.flush(), b"ghp_str");
    }
}
