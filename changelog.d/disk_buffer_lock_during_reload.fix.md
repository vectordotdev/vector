Fixed configuration reloads and rollbacks that fail because a closed disk buffer still holds its
lock briefly. Vector now waits up to five seconds for a disk buffer's lock before reopening it.

authors: bruceg
