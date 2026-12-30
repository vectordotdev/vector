Task transforms such as `reduce`, `aggregate`, `dedupe` and `tag_cardinality_limit` now send their output in batches instead of one event at a time, which lowers per-event overhead downstream.

authors: gwenaskell
