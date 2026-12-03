Increased the largest finite bucket in internal histograms from 4096 (2.0^12) to
131072 (2.0^17). Values such as events per request above 4096 were previously
all counted in the `+Inf` bucket, which made the reported maximum and upper
percentiles capped at 4096. Internal histograms now expose five additional
buckets, which adds series for Prometheus-based sinks, and the `+Inf` bucket
moves from index 25 to index 30.

authors: dd-sebastien-lb
