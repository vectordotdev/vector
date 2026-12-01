Reduced the memory used to detect ignored configuration fields. The schema used for this check now
covers only the component types present in the configuration, and is no longer kept for the
lifetime of the process.

authors: datadog-bits
