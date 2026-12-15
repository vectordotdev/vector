//! Limits how much resource and scope data an OTLP request expands into.
//!
//! OTLP encodes a resource and instrumentation scope once per group, but conversion copies them
//! into every log record, span, or metric data point event. Requests whose copied resource and
//! scope data would exceed the source's maximum decompressed body size are rejected before
//! conversion.

use std::fmt;

use crate::sources::util::decompression::max_decompressed_size_bytes;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ExpansionLimitExceeded {
    expanded: usize,
    limit: usize,
}

impl fmt::Display for ExpansionLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "OTLP request would expand to at least {} bytes of duplicated resource and scope \
             data, exceeding the {} byte limit",
            self.expanded, self.limit
        )
    }
}

/// Checks the duplicated metadata sizes of a request's resource groups against the limit.
pub(super) fn check_expansion(
    sizes: impl IntoIterator<Item = usize>,
) -> Result<(), ExpansionLimitExceeded> {
    check_expansion_with_limit(sizes, max_decompressed_size_bytes())
}

fn check_expansion_with_limit(
    sizes: impl IntoIterator<Item = usize>,
    limit: usize,
) -> Result<(), ExpansionLimitExceeded> {
    let expanded = sizes.into_iter().fold(0, usize::saturating_add);
    if expanded > limit {
        Err(ExpansionLimitExceeded { expanded, limit })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_expansion_up_to_limit() {
        assert_eq!(check_expansion_with_limit([40, 60], 100), Ok(()));
        assert_eq!(check_expansion_with_limit([], 0), Ok(()));
    }

    #[test]
    fn rejects_expansion_over_limit() {
        assert_eq!(
            check_expansion_with_limit([40, 61], 100),
            Err(ExpansionLimitExceeded {
                expanded: 101,
                limit: 100
            })
        );
    }

    #[test]
    fn saturates_instead_of_overflowing() {
        assert_eq!(
            check_expansion_with_limit([usize::MAX, 1], usize::MAX - 1),
            Err(ExpansionLimitExceeded {
                expanded: usize::MAX,
                limit: usize::MAX - 1
            })
        );
    }
}
