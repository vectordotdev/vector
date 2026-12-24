# Internal histograms have five more buckets {#internal-histogram-buckets}

## Summary

Internal histograms now have five more buckets, raising the largest finite bucket from 4096 (2^12) to
131072 (2^17). Previously, values above 4096, such as events per request, all landed in `+Inf`, which
capped the reported maximum and upper percentiles.

## Migration

Prometheus-based sinks expose five more series per internal histogram. Review cardinality limits and
any queries or alerts that rely on the `+Inf` bucket.

authors: dd-sebastien-lb
