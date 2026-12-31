The `csv` codec now quotes the first field of an event whenever it needs quotes. Previously the quotes could be missing, depending on the event encoded before it, which produced broken rows.

authors: danieljhkim
