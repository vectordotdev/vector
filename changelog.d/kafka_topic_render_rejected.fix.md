Fixed the `kafka` sink acknowledging events as delivered when the `topic` template could not be rendered, for example because a referenced field was missing. These events are now rejected, so sources with end-to-end acknowledgements may return an error or redeliver them. Events dropped by template confinement are still acknowledged.

authors: nnayan
