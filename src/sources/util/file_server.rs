use std::path::PathBuf;

use vector_lib::file_source::paths_provider::{Glob, MatchOptions};

use crate::internal_events::FileSourceInternalEventsEmitter;

pub(crate) fn build_glob_paths_provider(
    include: &[PathBuf],
    exclude: &[PathBuf],
    emitter: FileSourceInternalEventsEmitter,
) -> crate::Result<Glob<FileSourceInternalEventsEmitter>> {
    if include.is_empty() {
        return Err(
            "`include` configuration option must contain at least one file pattern.".into(),
        );
    }

    for (field, patterns) in [("include", include), ("exclude", exclude)] {
        for pattern in patterns {
            let pattern_str = pattern.to_str().ok_or_else(|| {
                format!(
                    "Glob pattern `{}` in `{field}` is not valid UTF-8.",
                    pattern.display()
                )
            })?;
            glob::Pattern::new(pattern_str).map_err(|error| {
                format!("Invalid glob pattern `{pattern_str}` in `{field}`: {error}.")
            })?;
        }
    }

    let exclude_patterns = exclude
        .iter()
        .map(|path_buf| path_buf.iter().collect::<PathBuf>())
        .collect::<Vec<PathBuf>>();

    Glob::new(include, &exclude_patterns, MatchOptions::default(), emitter)
        .ok_or("Invalid glob pattern in `include` or `exclude`.")
        .map_err(Into::into)
}
