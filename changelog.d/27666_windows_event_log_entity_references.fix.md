The `windows_event_log` source no longer drops XML entity references such as `&amp;` from `<Data>` element text and System section fields. References and the whitespace around them now reach the parsed values, and the value is trimmed as a whole.

authors: Inf1mum
