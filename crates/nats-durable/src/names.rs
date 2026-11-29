use crate::Error;

/// A store name, used in bucket, stream and subject names: up to 128 letters, digits, `_`
/// and `-`.
pub(crate) fn store(name: &str) -> Result<&str, Error> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    ok.then_some(name)
        .ok_or_else(|| Error::Id(name.to_string()))
}

/// A workflow id, used as a KV key and a subject token: letters, digits, `_`, `-` and `=`,
/// and inner dots.
pub(crate) fn workflow(id: &str) -> Result<&str, Error> {
    let ok = !id.is_empty()
        && id.len() <= 256
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '=' | '.'));
    ok.then_some(id).ok_or_else(|| Error::Id(id.to_string()))
}
