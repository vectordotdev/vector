The `remap` transform no longer panics when it can't forward the original event after a VRL runtime error. It now drops that event, logs an error, and keeps processing later events.

authors: JinchengCao
