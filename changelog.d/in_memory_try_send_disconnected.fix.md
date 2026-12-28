Fixed in-memory buffers with `when_full: drop_newest` or `overflow` treating a closed consumer as
full. All in-memory buffer modes now report an error for unsent events on disconnect instead of
falsely confirming delivery to sources waiting for acknowledgements.

authors: armleth
