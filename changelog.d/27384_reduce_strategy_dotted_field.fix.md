The `reduce` transform no longer merges a field twice per event when it has a merge strategy and its name contains a dot (for example `."srcHost.fqdn": concat`).
Previously the values of such fields were duplicated in the output for the `concat`, `concat_newline`, `concat_raw` and `array` strategies.

authors: pcbeingused33
