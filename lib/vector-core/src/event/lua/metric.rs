use std::collections::BTreeMap;

use mlua::prelude::*;

use super::{
    super::{
        Metric, MetricKind, MetricValue, StatisticKind,
        metric::{self, MetricSketch, MetricTags, TagValue, TagValueSet},
    },
    util::{LuaInt, table_to_timestamp, timestamp_to_table},
};
use crate::event::MetricTagMode;
use crate::metrics::AgentDDSketch;

pub struct LuaMetric {
    pub metric: Metric,
    pub tag_mode: MetricTagMode,
}

pub struct LuaMetricTags {
    pub tags: MetricTags,
    pub tag_mode: MetricTagMode,
}

impl IntoLua for MetricKind {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let kind = match self {
            MetricKind::Absolute => "absolute",
            MetricKind::Incremental => "incremental",
        };
        lua.create_string(kind).map(LuaValue::String)
    }
}

impl FromLua for MetricKind {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::String(s) if s == "absolute" => Ok(MetricKind::Absolute),
            LuaValue::String(s) if s == "incremental" => Ok(MetricKind::Incremental),
            _ => Err(LuaError::FromLuaConversionError {
                from: value.type_name(),
                to: String::from("MetricKind"),
                message: Some(
                    "Metric kind should be either \"incremental\" or \"absolute\"".to_string(),
                ),
            }),
        }
    }
}

impl IntoLua for StatisticKind {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let kind = match self {
            StatisticKind::Summary => "summary",
            StatisticKind::Histogram => "histogram",
        };
        lua.create_string(kind).map(LuaValue::String)
    }
}

impl FromLua for StatisticKind {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::String(s) if s == "summary" => Ok(StatisticKind::Summary),
            LuaValue::String(s) if s == "histogram" => Ok(StatisticKind::Histogram),
            _ => Err(LuaError::FromLuaConversionError {
                from: value.type_name(),
                to: String::from("StatisticKind"),
                message: Some(
                    "Statistic kind should be either \"summary\" or \"histogram\"".to_string(),
                ),
            }),
        }
    }
}

impl FromLua for TagValueSet {
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::Nil => Ok(Self::Single(TagValue::Bare)),
            LuaValue::Table(table) => {
                let mut string_values: Vec<String> = vec![];
                for value in table.sequence_values() {
                    match value {
                        Ok(value) => string_values.push(value),
                        Err(err) => {
                            return Err(LuaError::FromLuaConversionError {
                                from: "metric tag value",
                                to: String::from("string"),
                                message: Some(err.to_string()),
                            });
                        }
                    }
                }
                Ok(Self::from(string_values))
            }
            LuaValue::String(x) => Ok(Self::from([x.to_string_lossy()])),
            _ => Err(mlua::Error::FromLuaConversionError {
                from: value.type_name(),
                to: String::from("metric tag value"),
                message: None,
            }),
        }
    }
}

impl FromLua for MetricTags {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(BTreeMap::from_lua(value, lua)?))
    }
}

impl IntoLua for LuaMetricTags {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        match self.tag_mode {
            MetricTagMode::Full => Ok(LuaValue::Table(lua.create_table_from(
                self.tags.0.into_iter().map(|(key, value)| {
                    let value: Vec<_> = value
                        .into_iter()
                        .filter_map(|tag_value| tag_value.into_option().into_lua(lua).ok())
                        .collect();
                    (key, value)
                }),
            )?)),
            MetricTagMode::Single => Ok(LuaValue::Table(
                lua.create_table_from(self.tags.iter_single())?,
            )),
            MetricTagMode::Auto => unreachable!("Auto is not used by the lua transform"),
        }
    }
}

impl IntoLua for LuaMetric {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let tbl = lua.create_table()?;

        tbl.raw_set("name", self.metric.name())?;
        if let Some(namespace) = self.metric.namespace() {
            tbl.raw_set("namespace", namespace)?;
        }
        if let Some(ts) = self.metric.data.time.timestamp {
            tbl.raw_set("timestamp", timestamp_to_table(lua, ts)?)?;
        }
        if let Some(i) = self.metric.data.time.interval_ms {
            tbl.raw_set("interval_ms", i.get())?;
        }
        if let Some(tags) = self.metric.series.tags {
            tbl.raw_set(
                "tags",
                LuaMetricTags {
                    tags,
                    tag_mode: self.tag_mode,
                },
            )?;
        }
        tbl.raw_set("kind", self.metric.data.kind)?;

        match self.metric.data.value {
            MetricValue::NativeHistogram(_) => {
                return Err(LuaError::RuntimeError(
                    "Native histograms are not supported by Lua.".into(),
                ));
            }
            MetricValue::Counter { value } => {
                let counter = lua.create_table()?;
                counter.raw_set("value", value)?;
                tbl.raw_set("counter", counter)?;
            }
            MetricValue::Gauge { value } => {
                let gauge = lua.create_table()?;
                gauge.raw_set("value", value)?;
                tbl.raw_set("gauge", gauge)?;
            }
            MetricValue::Set { values } => {
                let set = lua.create_table()?;
                set.raw_set("values", lua.create_sequence_from(values)?)?;
                tbl.raw_set("set", set)?;
            }
            MetricValue::Distribution { samples, statistic } => {
                let distribution = lua.create_table()?;
                let sample_rates: Vec<_> = samples.iter().map(|s| s.rate).collect();
                let values: Vec<_> = samples.into_iter().map(|s| s.value).collect();
                distribution.raw_set("values", values)?;
                distribution.raw_set("sample_rates", sample_rates)?;
                distribution.raw_set("statistic", statistic)?;
                tbl.raw_set("distribution", distribution)?;
            }
            MetricValue::AggregatedHistogram {
                buckets,
                count,
                sum,
            } => {
                let aggregated_histogram = lua.create_table()?;
                let counts: Vec<_> = buckets.iter().map(|b| b.count).collect();
                let buckets: Vec<_> = buckets.into_iter().map(|b| b.upper_limit).collect();
                aggregated_histogram.raw_set("buckets", buckets)?;
                aggregated_histogram.raw_set("counts", counts)?;
                aggregated_histogram.raw_set("count", count)?;
                // An unreported sum leaves the key unset, so a script sees `nil` rather than a
                // zero it cannot distinguish from a real measurement.
                aggregated_histogram.raw_set("sum", sum)?;
                tbl.raw_set("aggregated_histogram", aggregated_histogram)?;
            }
            MetricValue::AggregatedSummary {
                quantiles,
                count,
                sum,
            } => {
                let aggregated_summary = lua.create_table()?;
                let values: Vec<_> = quantiles.iter().map(|q| q.value).collect();
                let quantiles: Vec<_> = quantiles.into_iter().map(|q| q.quantile).collect();
                aggregated_summary.raw_set("quantiles", quantiles)?;
                aggregated_summary.raw_set("values", values)?;
                aggregated_summary.raw_set("count", count)?;
                aggregated_summary.raw_set("sum", sum)?;
                tbl.raw_set("aggregated_summary", aggregated_summary)?;
            }
            MetricValue::Sketch { sketch } => {
                let sketch_tbl = match sketch {
                    MetricSketch::AgentDDSketch(ddsketch) => {
                        let sketch_tbl = lua.create_table()?;
                        sketch_tbl.raw_set("type", "ddsketch")?;
                        sketch_tbl.raw_set("count", ddsketch.count())?;
                        sketch_tbl.raw_set("min", ddsketch.min())?;
                        sketch_tbl.raw_set("max", ddsketch.max())?;
                        sketch_tbl.raw_set("sum", ddsketch.sum())?;
                        sketch_tbl.raw_set("avg", ddsketch.avg())?;

                        let bin_map = ddsketch.bin_map();
                        sketch_tbl.raw_set("k", bin_map.keys)?;
                        sketch_tbl.raw_set("n", bin_map.counts)?;
                        sketch_tbl
                    }
                };

                tbl.raw_set("sketch", sketch_tbl)?;
            }
        }

        Ok(LuaValue::Table(tbl))
    }
}

fn ints<T>(values: Vec<LuaInt<T>>) -> Vec<T> {
    values.into_iter().map(|LuaInt(value)| value).collect()
}

impl FromLua for Metric {
    #[allow(clippy::too_many_lines)]
    fn from_lua(value: LuaValue, _: &Lua) -> LuaResult<Self> {
        let table = match &value {
            LuaValue::Table(table) => table,
            other => {
                return Err(LuaError::FromLuaConversionError {
                    from: other.type_name(),
                    to: String::from("Metric"),
                    message: Some("Metric should be a Lua table".to_string()),
                });
            }
        };

        let name: String = table.raw_get("name")?;
        let timestamp = table
            .raw_get::<Option<LuaTable>>("timestamp")?
            .map(table_to_timestamp)
            .transpose()?;
        let interval_ms = table
            .raw_get::<Option<LuaInt<u32>>>("interval_ms")?
            .map(|LuaInt(interval_ms)| interval_ms);
        let namespace: Option<String> = table.raw_get("namespace")?;
        let tags: Option<MetricTags> = table.raw_get("tags")?;
        let kind = table
            .raw_get::<Option<MetricKind>>("kind")?
            .unwrap_or(MetricKind::Absolute);

        let value = if let Some(counter) = table.raw_get::<Option<LuaTable>>("counter")? {
            MetricValue::Counter {
                value: counter.raw_get("value")?,
            }
        } else if let Some(gauge) = table.raw_get::<Option<LuaTable>>("gauge")? {
            MetricValue::Gauge {
                value: gauge.raw_get("value")?,
            }
        } else if let Some(set) = table.raw_get::<Option<LuaTable>>("set")? {
            MetricValue::Set {
                values: set.raw_get("values")?,
            }
        } else if let Some(distribution) = table.raw_get::<Option<LuaTable>>("distribution")? {
            let values: Vec<f64> = distribution.raw_get("values")?;
            let rates = ints(distribution.raw_get("sample_rates")?);
            MetricValue::Distribution {
                samples: metric::zip_samples(values, rates),
                statistic: distribution.raw_get("statistic")?,
            }
        } else if let Some(aggregated_histogram) =
            table.raw_get::<Option<LuaTable>>("aggregated_histogram")?
        {
            let counts: Vec<u64> = ints(aggregated_histogram.raw_get("counts")?);
            let buckets: Vec<f64> = aggregated_histogram.raw_get("buckets")?;
            let count = counts.iter().sum();
            MetricValue::AggregatedHistogram {
                buckets: metric::zip_buckets(buckets, counts),
                count,
                sum: aggregated_histogram.raw_get("sum")?,
            }
        } else if let Some(aggregated_summary) =
            table.raw_get::<Option<LuaTable>>("aggregated_summary")?
        {
            let quantiles: Vec<f64> = aggregated_summary.raw_get("quantiles")?;
            let values: Vec<f64> = aggregated_summary.raw_get("values")?;
            MetricValue::AggregatedSummary {
                quantiles: metric::zip_quantiles(quantiles, values),
                count: aggregated_summary.raw_get::<LuaInt<u64>>("count")?.0,
                sum: aggregated_summary.raw_get("sum")?,
            }
        } else if let Some(sketch) = table.raw_get::<Option<LuaTable>>("sketch")? {
            let sketch_type: String = sketch.raw_get("type")?;
            match sketch_type.as_str() {
                "ddsketch" => {
                    let LuaInt(count) = sketch.raw_get("count")?;
                    let min: f64 = sketch.raw_get("min")?;
                    let max: f64 = sketch.raw_get("max")?;
                    let sum: f64 = sketch.raw_get("sum")?;
                    let avg: f64 = sketch.raw_get("avg")?;
                    let k = ints(sketch.raw_get("k")?);
                    let n = ints(sketch.raw_get("n")?);

                    AgentDDSketch::from_raw(count, min, max, sum, avg, &k, &n)
                        .map(|sketch| MetricValue::Sketch {
                            sketch: MetricSketch::AgentDDSketch(sketch),
                        })
                        .ok_or(LuaError::FromLuaConversionError {
                            from: value.type_name(),
                            to: String::from("Metric"),
                            message: Some(
                                "Invalid structure for converting to AgentDDSketch".to_string(),
                            ),
                        })?
                }
                x => {
                    return Err(LuaError::FromLuaConversionError {
                        from: value.type_name(),
                        to: String::from("Metric"),
                        message: Some(format!("Invalid sketch type '{x}' given")),
                    });
                }
            }
        } else {
            return Err(LuaError::FromLuaConversionError {
                from: value.type_name(),
                to: String::from("Metric"),
                message: Some("Cannot find metric value, expected presence one of \"counter\", \"gauge\", \"set\", \"distribution\", \"aggregated_histogram\", \"aggregated_summary\"".to_string()),
            });
        };

        Ok(Metric::new(name, kind, value)
            .with_namespace(namespace)
            .with_tags(tags)
            .with_timestamp(timestamp)
            .with_interval_ms(interval_ms.and_then(std::num::NonZeroU32::new)))
    }
}

#[cfg(test)]
mod test {
    use chrono::{Timelike, Utc, offset::TimeZone};
    use vector_common::assert_event_data_eq;

    use super::*;

    fn assert_metric(metric: Metric, tag_mode: MetricTagMode, assertions: Vec<&'static str>) {
        let lua = Lua::new();
        lua.globals()
            .set("metric", LuaMetric { metric, tag_mode })
            .unwrap();

        for assertion in assertions {
            assert!(
                lua.load(assertion).eval::<bool>().expect(assertion),
                "{assertion}"
            );
        }
    }

    #[test]
    fn into_lua_counter_full() {
        let metric = Metric::new(
            "example counter",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        )
        .with_namespace(Some("namespace_example"))
        .with_tags(Some(crate::metric_tags!("example tag" => "example value")))
        .with_timestamp(Some(
            Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                .single()
                .and_then(|t| t.with_nanosecond(11))
                .expect("invalid timestamp"),
        ));

        assert_metric(
            metric.clone(),
            MetricTagMode::Single,
            vec![
                "type(metric) == 'table'",
                "metric.name == 'example counter'",
                "metric.namespace == 'namespace_example'",
                "type(metric.timestamp) == 'table'",
                "metric.timestamp.year == 2018",
                "metric.timestamp.month == 11",
                "metric.timestamp.day == 14",
                "metric.timestamp.hour == 8",
                "metric.timestamp.min == 9",
                "metric.timestamp.sec == 10",
                "type(metric.tags) == 'table'",
                "metric.tags['example tag'] == 'example value'",
                "metric.kind == 'incremental'",
                "type(metric.counter) == 'table'",
                "metric.counter.value == 1",
            ],
        );
        assert_metric(
            metric,
            MetricTagMode::Full,
            vec![
                "type(metric) == 'table'",
                "metric.name == 'example counter'",
                "metric.namespace == 'namespace_example'",
                "type(metric.timestamp) == 'table'",
                "metric.timestamp.year == 2018",
                "metric.timestamp.month == 11",
                "metric.timestamp.day == 14",
                "metric.timestamp.hour == 8",
                "metric.timestamp.min == 9",
                "metric.timestamp.sec == 10",
                "type(metric.tags) == 'table'",
                "metric.tags['example tag'][1] == 'example value'",
                "metric.kind == 'incremental'",
                "type(metric.counter) == 'table'",
                "metric.counter.value == 1",
            ],
        );
    }

    #[test]
    fn read_multi_value_tag() {
        let metric = Metric::new(
            "example counter",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(BTreeMap::from([(
            "example tag".to_string(),
            TagValueSet::from(vec![
                TagValue::from("a".to_string()),
                TagValue::from("b".to_string()),
            ]),
        )]))));

        assert_metric(
            metric,
            MetricTagMode::Full,
            vec![
                "type(metric.tags) == 'table'",
                "metric.tags['example tag'][1] == 'a'",
                "metric.tags['example tag'][2] == 'b'",
            ],
        );
    }

    #[test]
    fn from_lua_tag_value_set_rejects_non_string_element() {
        let lua = Lua::new();

        let table = lua.create_table().unwrap();
        table.push("example value").unwrap();
        table.push(true).unwrap();

        let result = TagValueSet::from_lua(LuaValue::Table(table), &lua);

        assert!(matches!(
            result,
            Err(LuaError::FromLuaConversionError { .. })
        ));
    }

    #[test]
    #[expect(clippy::approx_constant, reason = "Matches the Lua test fixture")]
    fn into_lua_counter_minimal() {
        let metric = Metric::new(
            "example counter",
            MetricKind::Absolute,
            MetricValue::Counter {
                value: 0.577_215_66,
            },
        );

        for tag_mode in [MetricTagMode::Single, MetricTagMode::Full] {
            assert_metric(
                metric.clone(),
                tag_mode,
                vec![
                    "metric.timestamp == nil",
                    "metric.tags == nil",
                    "metric.kind == 'absolute'",
                    "metric.counter.value == 0.57721566",
                ],
            );
        }
    }

    #[test]
    #[expect(clippy::approx_constant, reason = "Matches the Lua test fixture")]
    fn into_lua_gauge() {
        let metric = Metric::new(
            "example gauge",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.618_033_9 },
        );
        assert_metric(
            metric,
            MetricTagMode::Single,
            vec!["metric.gauge.value == 1.6180339", "metric.counter == nil"],
        );
    }

    #[test]
    fn into_lua_set() {
        let metric = Metric::new(
            "example set",
            MetricKind::Incremental,
            MetricValue::Set {
                values: vec!["value".into(), "another value".into()]
                    .into_iter()
                    .collect(),
            },
        );
        assert_metric(
            metric,
            MetricTagMode::Single,
            vec![
                "type(metric.set) == 'table'",
                "type(metric.set.values) == 'table'",
                "#metric.set.values == 2",
                "metric.set.values[1] == 'another value'",
                "metric.set.values[2] == 'value'",
            ],
        );
    }

    #[test]
    fn into_lua_distribution() {
        let metric = Metric::new(
            "example distribution",
            MetricKind::Incremental,
            MetricValue::Distribution {
                samples: crate::samples![1.0 => 10, 1.0 => 20],
                statistic: StatisticKind::Histogram,
            },
        );
        assert_metric(
            metric,
            MetricTagMode::Single,
            vec![
                "type(metric.distribution) == 'table'",
                "#metric.distribution.values == 2",
                "metric.distribution.values[1] == 1",
                "metric.distribution.values[2] == 1",
                "#metric.distribution.sample_rates == 2",
                "metric.distribution.sample_rates[1] == 10",
                "metric.distribution.sample_rates[2] == 20",
            ],
        );
    }

    #[test]
    fn into_lua_aggregated_histogram() {
        let metric = Metric::new(
            "example histogram",
            MetricKind::Incremental,
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 20, 2.0 => 10, 4.0 => 45, 8.0 => 12],
                count: 87,
                sum: Some(975.2),
            },
        );
        assert_metric(
            metric,
            MetricTagMode::Single,
            vec![
                "type(metric.aggregated_histogram) == 'table'",
                "#metric.aggregated_histogram.buckets == 4",
                "metric.aggregated_histogram.buckets[1] == 1",
                "metric.aggregated_histogram.buckets[4] == 8",
                "#metric.aggregated_histogram.counts == 4",
                "metric.aggregated_histogram.counts[1] == 20",
                "metric.aggregated_histogram.counts[4] == 12",
                "metric.aggregated_histogram.count == 87",
                "metric.aggregated_histogram.sum == 975.2",
            ],
        );
    }

    /// A histogram that reports no sum leaves the key unset, so a script sees `nil` and can tell
    /// "not reported" apart from a measured zero. Note that a script doing arithmetic on `sum`
    /// without checking will now fail for these histograms.
    #[test]
    fn into_lua_aggregated_histogram_without_sum() {
        let metric = Metric::new(
            "example histogram",
            MetricKind::Incremental,
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 20, 2.0 => 10],
                count: 30,
                sum: None,
            },
        );
        assert_metric(
            metric,
            MetricTagMode::Single,
            vec![
                "type(metric.aggregated_histogram) == 'table'",
                "metric.aggregated_histogram.count == 30",
                "metric.aggregated_histogram.sum == nil",
            ],
        );
    }

    #[test]
    fn from_lua_aggregated_histogram_without_sum() {
        let value = r#"{
            name = "example histogram",
            kind = "absolute",
            aggregated_histogram = {
                buckets = {1.0, 2.0},
                counts = {20, 10}
            }
        }"#;
        let expected = Metric::new(
            "example histogram",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 20, 2.0 => 10],
                count: 30,
                sum: None,
            },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn into_lua_aggregated_summary() {
        let metric = Metric::new(
            "example summary",
            MetricKind::Incremental,
            MetricValue::AggregatedSummary {
                quantiles: crate::quantiles![
                    0.1 => 2.0, 0.25 => 3.0, 0.5 => 5.0, 0.75 => 8.0, 0.9 => 7.0, 0.99 => 9.0, 1.0 => 10.0
                ],
                count: 197,
                sum: 975.2,
            },
        );

        assert_metric(
            metric,
            MetricTagMode::Single,
            vec![
                "type(metric.aggregated_summary) == 'table'",
                "#metric.aggregated_summary.quantiles == 7",
                "metric.aggregated_summary.quantiles[2] == 0.25",
                "#metric.aggregated_summary.values == 7",
                "metric.aggregated_summary.values[3] == 5",
                "metric.aggregated_summary.count == 197",
                "metric.aggregated_summary.sum == 975.2",
            ],
        );
    }

    #[test]
    #[expect(clippy::approx_constant, reason = "Matches the Lua test fixture")]
    fn from_lua_counter_minimal() {
        let value = r#"{
            name = "example counter",
            counter = {
                value = 0.57721566
            }
        }"#;
        let expected = Metric::new(
            "example counter",
            MetricKind::Absolute,
            MetricValue::Counter {
                value: 0.577_215_66,
            },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn from_lua_counter_full() {
        let value = r#"{
            name = "example counter",
            namespace = "example_namespace",
            timestamp = {
                year = 2018,
                month = 11,
                day = 14,
                hour = 8,
                min = 9,
                sec = 10
            },
            tags = {
                ["example tag"] = "example value"
            },
            kind = "incremental",
            counter = {
                value = 1
            }
        }"#;
        let expected = Metric::new(
            "example counter",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        )
        .with_namespace(Some("example_namespace"))
        .with_tags(Some(crate::metric_tags!("example tag" => "example value")))
        .with_timestamp(Some(
            Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                .single()
                .expect("invalid timestamp"),
        ));
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn set_multi_valued_tags() {
        let value = r#"{
            name = "example counter",
            namespace = "example_namespace",
            timestamp = {
                year = 2018,
                month = 11,
                day = 14,
                hour = 8,
                min = 9,
                sec = 10
            },
            tags = {
                ["example tag"] = {"a", "b"}
            },
            kind = "incremental",
            counter = {
                value = 1
            }
        }"#;
        let expected = Metric::new(
            "example counter",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        )
        .with_namespace(Some("example_namespace"))
        .with_tags(Some(MetricTags(BTreeMap::from([(
            "example tag".to_string(),
            TagValueSet::from(vec![
                TagValue::from("a".to_string()),
                TagValue::from("b".to_string()),
            ]),
        )]))))
        .with_timestamp(Some(
            Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                .single()
                .expect("invalid timestamp"),
        ));
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    #[expect(clippy::approx_constant, reason = "Matches the Lua test fixture")]
    fn from_lua_gauge() {
        let value = r#"{
            name = "example gauge",
            gauge = {
                value = 1.6180339
            }
        }"#;
        let expected = Metric::new(
            "example gauge",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.618_033_9 },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn from_lua_set() {
        let value = r#"{
            name = "example set",
            set = {
                values = { "value", "another value" }
            }
        }"#;
        let expected = Metric::new(
            "example set",
            MetricKind::Absolute,
            MetricValue::Set {
                values: vec!["value".into(), "another value".into()]
                    .into_iter()
                    .collect(),
            },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn from_lua_truncates_fractional_integer_fields() {
        let value = r#"{
            name = "example distribution",
            timestamp = {
                year = 2018,
                month = 11,
                day = 14,
                hour = 8,
                min = 9,
                sec = 10,
                nanosec = 1e9 / 3
            },
            interval_ms = 1000 / 3,
            distribution = {
                values = { 1.0 },
                sample_rates = { 10 / 4 },
                statistic = "histogram"
            }
        }"#;
        let expected = Metric::new(
            "example distribution",
            MetricKind::Absolute,
            MetricValue::Distribution {
                samples: crate::samples![1.0 => 2],
                statistic: StatisticKind::Histogram,
            },
        )
        .with_timestamp(Some(
            Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                .single()
                .and_then(|t| t.with_nanosecond(333_333_333))
                .expect("invalid timestamp"),
        ))
        .with_interval_ms(std::num::NonZeroU32::new(333));
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn from_lua_truncates_fractional_numeric_strings() {
        let value = r#"{
            name = "example counter",
            interval_ms = "333.9",
            counter = { value = 1 }
        }"#;
        let metric = Lua::new().load(value).eval::<Metric>().unwrap();
        assert_eq!(metric.interval_ms(), std::num::NonZeroU32::new(333));
    }

    #[test]
    fn from_lua_rejects_out_of_range_integer_fields() {
        let value = r#"{
            name = "example counter",
            interval_ms = -1.5,
            counter = { value = 1 }
        }"#;
        assert!(Lua::new().load(value).eval::<Metric>().is_err());
    }

    #[test]
    fn from_lua_distribution() {
        let value = r#"{
            name = "example distribution",
            distribution = {
                values = { 1.0, 1.0 },
                sample_rates = { 10, 20 },
                statistic = "histogram"
            }
        }"#;
        let expected = Metric::new(
            "example distribution",
            MetricKind::Absolute,
            MetricValue::Distribution {
                samples: crate::samples![1.0 => 10, 1.0 => 20],
                statistic: StatisticKind::Histogram,
            },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn from_lua_aggregated_histogram() {
        let value = r#"{
            name = "example histogram",
            aggregated_histogram = {
                buckets = { 1, 2, 4, 8 },
                counts = { 20, 10, 45, 12 },
                sum = 975.2
            }
        }"#;
        let expected = Metric::new(
            "example histogram",
            MetricKind::Absolute,
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 20, 2.0 => 10, 4.0 => 45, 8.0 => 12],
                count: 87,
                sum: Some(975.2),
            },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }

    #[test]
    fn from_lua_aggregated_summary() {
        let value = r#"{
            name = "example summary",
            aggregated_summary = {
                quantiles = { 0.1, 0.25, 0.5, 0.75, 0.9, 0.99, 1.0 },
                values = { 2.0, 3.0, 5.0, 8.0, 7.0, 9.0, 10.0 },
                count = 197,
                sum = 975.2
            }
        }"#;
        let expected = Metric::new(
            "example summary",
            MetricKind::Absolute,
            MetricValue::AggregatedSummary {
                quantiles: crate::quantiles![
                    0.1 => 2.0, 0.25 => 3.0, 0.5 => 5.0, 0.75 => 8.0, 0.9 => 7.0, 0.99 => 9.0, 1.0 => 10.0
                ],
                count: 197,
                sum: 975.2,
            },
        );
        assert_event_data_eq!(Lua::new().load(value).eval::<Metric>().unwrap(), expected);
    }
}
