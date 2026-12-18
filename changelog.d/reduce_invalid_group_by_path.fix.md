The `reduce` transform now rejects invalid `group_by` paths during configuration
validation. Previously, an invalid path was silently ignored, which could merge
events that were meant to be reduced in separate groups.

authors: pcbeingused33
