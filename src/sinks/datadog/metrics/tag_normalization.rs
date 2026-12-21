use std::sync::LazyLock;

use regex::Regex;

static LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{L}$").unwrap());
static DIGIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Nd}$").unwrap());

pub(super) fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut tags: Vec<_> = tags
        .into_iter()
        .map(|tag| normalize_tag(&tag))
        .filter(|tag| !tag.is_empty())
        .collect();
    tags.sort_unstable();
    tags.dedup();
    tags
}

fn matches_category(value: char, category: &Regex) -> bool {
    let mut encoded = [0; 4];
    category.is_match(value.encode_utf8(&mut encoded))
}

/// The metrics intake's standard tag normalization, without arbitrary tag values.
///
/// The limits apply before appending a character, so a final UTF-8 character can exceed 200 bytes.
/// <https://github.com/DataDog/datadog-agent/blob/1944a6d80beb3ebeae276f8ba1b98d52a8fbbb49/pkg/metrics/tagname/SPEC.md>
pub(super) fn normalize_tag(tag: &str) -> String {
    let mut output = String::with_capacity(tag.len().min(203));
    for (offset, value) in tag.char_indices() {
        if output.len() >= 200 || offset > 400 {
            break;
        }
        if value.is_ascii_alphabetic() || (!value.is_ascii() && matches_category(value, &LETTER)) {
            // Simple lowercase maps one scalar to one scalar, including İ to i.
            output.push(
                value
                    .to_lowercase()
                    .next()
                    .expect("lowercase is never empty"),
            );
        } else if value == ':' {
            output.push(value);
        } else if !output.is_empty() {
            if matches!(value, '.' | '/' | '-')
                || value.is_ascii_digit()
                || (!value.is_ascii() && matches_category(value, &DIGIT))
            {
                output.push(value);
            } else if !output.ends_with('_') {
                output.push('_');
            }
        }
    }
    if output.ends_with('_') {
        output.truncate(output.len() - 1);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::normalize_tag;

    #[test]
    fn matches_metrics_intake_utf8_reference_vectors() {
        let vectors = include_str!("testdata/tag-normalization.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| serde_json::from_str::<(String, String)>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(vectors.len(), 83);
        for (input, expected) in vectors {
            assert_eq!(normalize_tag(&input), expected, "input: {input:?}");
        }
    }
}
