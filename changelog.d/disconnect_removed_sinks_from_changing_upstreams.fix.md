Fixed a configuration reload deadlock when removing a sink in the same reload that changes or removes its upstream while a sibling sink's reused buffer is full. Events queued upstream of a removed sink are now delivered during the reload. If the upstream is still blocked after 30 seconds, the removed sink is abandoned: events that can no longer reach it fail their acknowledgements and are reported as dropped.

authors: bruceg
