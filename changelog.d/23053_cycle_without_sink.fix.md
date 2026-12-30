Vector now reports a cycle between transforms even when none of them leads to a sink. Before, `vector test` could run out of memory and `vector` could crash with a stack overflow on such a config.

authors: MinhazCodes-R
