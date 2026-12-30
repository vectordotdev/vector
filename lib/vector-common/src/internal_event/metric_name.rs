use strum::{AsRefStr, Display, EnumIter, IntoEnumIterator as _, IntoStaticStr};

/// Canonical list of all per-component internal metric names emitted by Vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Display, AsRefStr, IntoStaticStr, EnumIter)]
#[strum(serialize_all = "snake_case", const_into_str)]
pub enum CounterName {
    ComponentReceivedEventsTotal,
    ComponentReceivedEventBytesTotal,
    ComponentReceivedBytesTotal,
    ComponentSentEventsTotal,
    ComponentSentEventBytesTotal,
    ComponentSentBytesTotal,
    ComponentDiscardedEventsTotal,
    ComponentErrorsTotal,
    ComponentTimedOutEventsTotal,
    ComponentTimedOutRequestsTotal,
    ComponentLoadShedRequestsTotal,
    BufferReceivedEventsTotal,
    BufferReceivedBytesTotal,
    BufferSentEventsTotal,
    BufferSentBytesTotal,
    BufferDiscardedEventsTotal,
    BufferDiscardedBytesTotal,
    BufferErrorsTotal,
    // Internal events from src/internal_events/
    AggregateEventsRecordedTotal,
    AggregateFailedUpdatesTotal,
    AggregateFlushesTotal,
    ApiStartedTotal,
    CheckpointsTotal,
    ChecksumErrorsTotal,
    CollectCompletedTotal,
    CommandExecutedTotal,
    ConnectionEstablishedTotal,
    ConnectionSendErrorsTotal,
    ConnectionShutdownTotal,
    ContainerProcessedEventsTotal,
    ContainersUnwatchedTotal,
    ContainersWatchedTotal,
    DecoderBomRemovalsTotal,
    DecoderMalformedReplacementWarningsTotal,
    DorisBytesLoadedTotal,
    DorisRowsFilteredTotal,
    DorisRowsLoadedTotal,
    EncoderUnmappableReplacementWarningsTotal,
    EventsDiscardedTotal,
    FilesAddedTotal,
    FilesDeletedTotal,
    FilesResumedTotal,
    FilesUnwatchedBytesUnreadTotal,
    FilesUnwatchedTotal,
    FilesUnwatchedWithUnknownBytesTotal,
    GrpcServerMessagesReceivedTotal,
    GrpcServerMessagesSentTotal,
    HttpClientErrorsTotal,
    HttpClientRequestsSentTotal,
    HttpClientResponsesTotal,
    HttpServerRequestsReceivedTotal,
    HttpServerResponsesSentTotal,
    KafkaConsumedMessagesBytesTotal,
    KafkaConsumedMessagesTotal,
    KafkaProducedMessagesBytesTotal,
    KafkaProducedMessagesTotal,
    KafkaRequestsBytesTotal,
    KafkaRequestsTotal,
    KafkaResponsesBytesTotal,
    KafkaResponsesTotal,
    MetadataRefreshFailedTotal,
    MetadataRefreshSuccessfulTotal,
    ParseErrorsTotal,
    QuitTotal,
    ReloadedTotal,
    RewrittenTimestampEventsTotal,
    SqsMessageDeferSucceededTotal,
    SqsMessageDeleteSucceededTotal,
    SqsMessageProcessingSucceededTotal,
    SqsMessageReceiveSucceededTotal,
    SqsMessageReceivedMessagesTotal,
    StaleEventsFlushedTotal,
    StartedTotal,
    StoppedTotal,
    TagCardinalityUntrackedEventsTotal,
    TagValueLimitExceededTotal,
    TopologyDiskBufferLifecycleEventsTotal,
    ValueLimitReachedTotal,
    WebsocketBytesSentTotal,
    WebsocketMessagesSentTotal,
    WindowsServiceInstallTotal,
    WindowsServiceRestartTotal,
    WindowsServiceStartTotal,
    WindowsServiceStopTotal,
    WindowsServiceUninstallTotal,
    K8sEventNamespaceAnnotationFailuresTotal,
    K8sEventNodeAnnotationFailuresTotal,
    K8sFormatPickerEdgeCasesTotal,
    K8sDockerFormatParseFailuresTotal,
    K8sMergedLineTruncatedTotal,
    SqsS3EventRecordIgnoredTotal,
    ComponentAllocatedBytesTotal,
    ComponentDeallocatedBytesTotal,
    MemoryEnrichmentTableFailedInsertionsTotal,
    MemoryEnrichmentTableFailedReadsTotal,
    MemoryEnrichmentTableFlushesTotal,
    MemoryEnrichmentTableInsertionsTotal,
    MemoryEnrichmentTableReadsTotal,
    MemoryEnrichmentTableRemovedTotal,
    MemoryEnrichmentTableTtlExpirationsTotal,
    ComponentCpuUsageNsTotal,
    DatadogLogsEventsTruncatedTotal,
    DatadogLogsReservedAttributeConflictsTotal,
    // Data-plane counter names emitted by the `host_metrics` source.
    CpuSecondsTotal,
    CgroupCpuUsageSecondsTotal,
    CgroupCpuUserSecondsTotal,
    CgroupCpuSystemSecondsTotal,
    DiskReadBytesTotal,
    DiskReadsCompletedTotal,
    DiskWrittenBytesTotal,
    DiskWritesCompletedTotal,
    MemorySwappedInBytesTotal,
    MemorySwappedOutBytesTotal,
    MemoryOomKillEventsTotal,
    NetworkReceiveBytesTotal,
    NetworkReceiveErrsTotal,
    NetworkReceivePacketsTotal,
    NetworkTransmitBytesTotal,
    NetworkTransmitPacketsDropTotal,
    NetworkTransmitPacketsTotal,
    NetworkTransmitErrsTotal,
    ProcessRuntimeTotal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Display, AsRefStr, IntoStaticStr, EnumIter)]
#[strum(serialize_all = "snake_case", const_into_str)]
pub enum HistogramName {
    ComponentReceivedEventsCount,
    ComponentReceivedBytes,
    BufferSendDurationSeconds,
    ComponentLatencySeconds,
    SourceLagTimeSeconds,
    SourceSendLatencySeconds,
    SourceSendBatchLatencySeconds,
    AdaptiveConcurrencyAveragedRtt,
    AdaptiveConcurrencyBackPressure,
    AdaptiveConcurrencyInFlight,
    AdaptiveConcurrencyLimit,
    AdaptiveConcurrencyObservedRtt,
    AdaptiveConcurrencyPastRttMean,
    AdaptiveConcurrencyReachedLimit,
    S3ObjectProcessingSucceededDurationSeconds,
    S3ObjectProcessingFailedDurationSeconds,
    CollectDurationSeconds,
    CommandExecutionDurationSeconds,
    GrpcServerHandlerDurationSeconds,
    HttpServerHandlerDurationSeconds,
    HttpClientRttSeconds,
    HttpClientResponseRttSeconds,
    HttpClientErrorRttSeconds,
    SourceBufferUtilization,
    TransformBufferUtilization,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Display, AsRefStr, IntoStaticStr, EnumIter)]
#[strum(serialize_all = "snake_case", const_into_str)]
pub enum GaugeName {
    ComponentLatencyMeanSeconds,
    ComponentRequestActive,
    ComponentRequestConcurrencyLimit,
    SourceBufferMaxSizeEvents,
    SourceBufferMaxSizeBytes,
    SourceBufferUtilizationLevel,
    SourceBufferUtilizationMean,
    TransformBufferMaxSizeEvents,
    TransformBufferMaxSizeBytes,
    TransformBufferUtilizationLevel,
    TransformBufferUtilizationMean,
    BufferMaxSizeEvents,
    BufferMaxSizeBytes,
    BufferSizeEvents,
    BufferSizeBytes,
    Utilization,
    ComponentAllocatedBytes,
    OpenFiles,
    UptimeSeconds,
    BuildInfo,
    KafkaQueueMessages,
    KafkaQueueMessagesBytes,
    KafkaConsumerLag,
    LuaMemoryUsedBytes,
    OpenConnections,
    ActiveEndpoints,
    SplunkPendingAcks,
    ActiveClients,
    MemoryEnrichmentTableObjectsCount,
    MemoryEnrichmentTableByteSize,
    TagCardinalityTrackedKeys,
    SecurityConfinementDisabled,
    PrometheusKubernetesServiceDiscoveryTargetsDiscovered,
    // Data-plane gauge names emitted by the `host_metrics` source.
    Load1,
    Load5,
    Load15,
    Uptime,
    BootTime,
    CgroupMemoryCurrentBytes,
    CgroupMemoryAnonBytes,
    CgroupMemoryFileBytes,
    CgroupMemoryAnonActiveBytes,
    CgroupMemoryAnonInactiveBytes,
    CgroupMemoryFileActiveBytes,
    CgroupMemoryFileInactiveBytes,
    LogicalCpus,
    PhysicalCpus,
    MemoryTotalBytes,
    MemoryFreeBytes,
    MemoryAvailableBytes,
    MemoryActiveBytes,
    MemoryBuffersBytes,
    MemoryCachedBytes,
    MemorySharedBytes,
    MemoryUsedBytes,
    MemoryInactiveBytes,
    MemoryWiredBytes,
    MemorySwapFreeBytes,
    MemorySwapTotalBytes,
    MemorySwapUsedBytes,
    ProcessCpuUsage,
    ProcessMemoryUsage,
    ProcessMemoryVirtualUsage,
    FilesystemFreeBytes,
    FilesystemTotalBytes,
    FilesystemUsedBytes,
    FilesystemUsedRatio,
    FilesystemInodesTotal,
    FilesystemInodesFree,
    FilesystemInodesUsed,
    FilesystemInodesUsedRatio,
    TcpConnectionsTotal,
    TcpTxQueuedBytesTotal,
    TcpRxQueuedBytesTotal,
    TemperatureCelsius,
    TemperatureMaxCelsius,
    TemperatureCriticalCelsius,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternalMetricKind {
    Counter,
    Gauge,
    Histogram,
}

/// Returns an iterator over every known Vector metric name paired with its kind.
pub fn all_metrics() -> impl Iterator<Item = (&'static str, InternalMetricKind)> {
    CounterName::iter()
        .map(|n| (n.into_str(), InternalMetricKind::Counter))
        .chain(GaugeName::iter().map(|n| (n.into_str(), InternalMetricKind::Gauge)))
        .chain(HistogramName::iter().map(|n| (n.into_str(), InternalMetricKind::Histogram)))
}

#[cfg(test)]
mod tests {
    use strum::IntoEnumIterator;

    use super::{CounterName, GaugeName, HistogramName};

    #[test]
    fn counters_end_in_total() {
        for variant in CounterName::iter() {
            let name = variant.into_str();
            assert!(
                name.ends_with("_total"),
                "counter `{name}` must end in `_total`"
            );
        }
    }

    #[test]
    fn digit_containing_names_do_not_split_digits() {
        const LOAD5: &str = GaugeName::Load5.into_str();
        assert_eq!(LOAD5, "load5");
        assert_eq!(GaugeName::Load1.into_str(), "load1");
        assert_eq!(GaugeName::Load15.into_str(), "load15");
        assert_eq!(
            CounterName::SqsS3EventRecordIgnoredTotal.into_str(),
            "sqs_s3_event_record_ignored_total"
        );
        assert_eq!(
            CounterName::K8sEventNamespaceAnnotationFailuresTotal.into_str(),
            "k8s_event_namespace_annotation_failures_total"
        );
        assert_eq!(
            HistogramName::S3ObjectProcessingSucceededDurationSeconds.into_str(),
            "s3_object_processing_succeeded_duration_seconds"
        );
    }
}
