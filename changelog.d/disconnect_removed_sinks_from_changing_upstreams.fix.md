Fixed a configuration reload deadlock when removing a sink in the same reload that changes or removes its upstream producer while a sibling sink's reused buffer is full. Removed sinks are now disconnected from changing or removed upstream fanouts before those producers' control channels are dropped.

authors: bruceg
