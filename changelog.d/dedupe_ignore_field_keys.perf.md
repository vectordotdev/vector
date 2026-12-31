Reduced the CPU cost of the `dedupe` transform when `fields.ignore` is set, especially for events with many fields. Each field name is now parsed once instead of on every event.

authors: armleth
