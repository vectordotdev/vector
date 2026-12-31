Fixed the `loki` sink acknowledging events as delivered when they could not be encoded, for example when the configured codec's schema requires a field the event does not have. The sink sent an empty line to Loki for these events; they are now rejected and nothing is sent, so sources with end-to-end acknowledgements may return an error or redeliver them.

authors: nnayan
