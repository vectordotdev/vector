Fixed transforms holding on to a sink's buffer after a configuration reload removed or changed that
sink. A transform previously released the sink only when it sent its next events to that output, so
a sink behind an idle transform, or behind a rarely used named output such as a `route` branch, kept
its disk buffer locked. A later reload that opened the same disk buffer could then fail. Transforms
now release removed and changed sinks as soon as the reload happens, even while another output of the
same transform is blocked by backpressure.

authors: bruceg
