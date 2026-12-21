Fixed in-memory buffers configured with `when_full: drop_newest` or `when_full: overflow` treating
a disconnected receiver as a full buffer instead of returning an error. Senders now propagate the
disconnect error and mark unsent event finalizers as errored so sources using end-to-end
acknowledgements do not receive false delivery confirmations.

authors: armleth
