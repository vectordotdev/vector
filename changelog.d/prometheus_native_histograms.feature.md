The `prometheus_remote_write` source and sink now support pass-through of Remote Write v1
native histograms with exponential schemas from -4 through 8. Set the sink's
`batch.aggregate: false` to preserve multiple timestamps per series. Classic and native
histograms can coexist in the same request. Automatic conversion to other sink formats
is not supported.

authors: l1n sanjams2 laflechejonathan
