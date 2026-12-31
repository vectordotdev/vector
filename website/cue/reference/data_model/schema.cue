package metadata

data_model: schema: {
	log: {
		description: """
			A Vector log event is a structured representation of a
			point-in-time event. It contains an arbitrary set of
			fields that describe the event.
			A key tenet of Vector is to remain schema neutral. This
			ensures that Vector can work with any schema, supporting
			legacy and future schemas as your needs evolve. Vector
			does not require any specific fields, and each component
			will document the fields it provides.
			"""
		required: false
		type: object: {
			examples: [
				{
					"host":      "my.host.com"
					"message":   "Hello world"
					"timestamp": "2020-11-01T21:15:47+00:00"
					"custom":    "field"
				},
			]
			options: {
				"*": {
					description: "An arbitrary set of key/value pairs that can be infinitely nested."
					required:    false
					type: "*": {}
				}
			}
		}
	}

	metric: {
		description: """
			A Vector metric event represents a numerical operation
			performed on a time series. Unlike other tools, metrics
			in Vector are first class citizens, they are not represented
			as structured logs. This makes them interoperable with
			various metrics services without the need for any
			transformation.

			Vector's metric data model favors accuracy and correctness over
			ideological purity. Therefore, Vector's metric types are a
			conglomeration of various metric types found in the wild, such as
			Prometheus and StatsD. This	ensures metric data is _correctly_
			interoperable between systems.

			Each metric has exactly one value field, named after its type:
			`counter`, `gauge`, `set`, `distribution`, `aggregated_histogram`,
			`aggregated_summary`, or `sketch`.
			"""
		required: false
		type: object: {
			examples: []
			options: {
				counter: {
					description: """
						A single value that can be incremented or reset to a zero value but *not* decremented.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							value: {
								description: "The value to increment the counter by. Can only be positive."
								required:    true
								type: float: {
									examples: [1.0, 10.0, 500.0]
								}
							}
						}
					}
				}

				distribution: {
					description: """
						A distribution represents a distribution of
						sampled values. It is used with services
						that support global histograms and summaries.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							samples: {
								description: "The set of sampled values. Each sample is an object with a `value` (float) and a `rate` (unsigned integer), the rate at which the value was sampled."
								required:    true
								type: array: items: type: object: {
									examples: []
									options: {
										rate: {
											description: "The rate at which this value was sampled."
											required:    true
											type: uint: {
												examples: [12, 43, 25]
												unit:     null
											}
										}
										value: {
											description: "The value being sampled."
											required:    true
											type: float: {
												examples: [12.0, 43.3, 25.2]
											}
										}
									}
								}
							}
							statistic: {
								description: "The statistic to be calculated from the values."
								required:    true
								type: string: {
									enum: {
										histogram: "Counts values in buckets."
										summary:   "Calculates quantiles of values."
									}
								}
							}
						}
					}
				}

				gauge: {
					description: """
						A gauge represents a point-in-time value
						that can increase and decrease. Vector's
						internal gauge type represents changes to
						that value. Gauges should be used to track
						fluctuations in values, like current memory
						or CPU usage.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							value: {
								description: "A specific point-in-time value for the gauge."
								required:    true
								type: float: {
									examples: [1.0, 10.0, 500.0]
								}
							}
						}
					}
				}

				aggregated_histogram: {
					description: """
						Also called a **timer**. A histogram samples
						observations (usually things like request
						durations or response sizes) and counts them
						in configurable buckets. It also provides the
						total number of observed values and, when the
						source reports one, their sum.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							buckets: {
								description: "The set of buckets containing the histogram values. Each bucket is an object with an `upper_limit` (float) and the `count` (unsigned integer), the number of values in that bucket. In JSON, infinite and NaN limits are written as the strings `inf`, `-inf`, and `NaN`."
								required:    true
								type: array: items: type: object: {
									examples: []
									options: {
										count: {
											description: "The number of values contained within this bucket."
											required:    true
											type: uint: {
												examples: [1, 10, 25, 100]
												unit:     null
											}
										}
										upper_limit: {
											description: "The upper limit of the samples within the bucket. In JSON, infinite and NaN limits are written as the strings `inf`, `-inf`, and `NaN`."
											required:    true
											type: float: {
												examples: [12.0, 43.3, 25.2]
											}
										}
									}
								}
							}
							count: {
								description: "The total number of values contained within the histogram."
								required:    true
								type: uint: {
									examples: [1, 10, 25, 100]
									unit:     null
								}
							}
							sum: {
								description: "The sum of all values contained within the histogram. Not every source reports a sum, so it can be missing. A missing sum isn't the same as a sum of zero."
								required:    false
								type: float: {
									examples: [1.0, 10.0, 25.0, 100.0]
								}
							}
						}
					}
				}

				interval_ms: {
					description: "The time interval represented by the value of this metric."
					required:    false
					type: uint: {}
				}

				"kind": {
					description: "The metric value kind."
					required:    true
					type: string: {
						enum: {
							absolute:    "The metric value is absolute and replaces values as it is received downstream."
							incremental: "The metric value increments a cumulated value as it is received downstream."
						}
					}
				}

				"name": {
					description: "The metric name."
					required:    true
					type: string: {
						examples: ["memory_available_bytes"]
					}
				}

				"namespace": {
					description: "The metric namespace. Depending on the service, this will prepend the name or use native namespacing facilities."
					required:    false
					type: string: {
						examples: ["host", "apache", "nginx"]
					}
				}

				set: {
					description: """
						A set represents an array of unique values.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							values: {
								description: "The list of unique values."
								required:    true
								type: array: items: type: string: {
									examples: ["value1", "value2"]
								}
							}
						}
					}
				}

				sketch: {
					description: """
						A sketch is a compact summary of observed values
						that can answer quantile queries with bounded
						error. Vector uses the DDSketch format of the
						Datadog Agent.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							sketch: {
								description: "The sketch, keyed by its format. `AgentDDSketch` is the only format. Its object has the fields `count` (unsigned integer), `min`, `max`, `sum`, and `avg` (floats), and `bins`, an object with two arrays of the same length: `k` (integer bin keys) and `n` (unsigned integer bin counts)."
								required:    true
								type: object: {
									examples: []
									options: {
										AgentDDSketch: {
											description: "A DDSketch in the format used by the Datadog Agent."
											required:    true
											type: object: {
												examples: []
												options: {
													avg: {
														description: "The average of the observed values."
														required:    true
														type: float: {}
													}
													bins: {
														description: "The bins of the sketch, as two arrays of the same length."
														required:    true
														type: object: {
															examples: []
															options: {
																k: {
																	description: "The key of each bin."
																	required:    true
																	type: array: items: type: int: {}
																}
																n: {
																	description: "The number of values in each bin."
																	required:    true
																	type: array: items: type: uint: {
																		unit: null
																	}
																}
															}
														}
													}
													count: {
														description: "The number of observed values."
														required:    true
														type: uint: {
															unit: null
														}
													}
													max: {
														description: "The largest observed value."
														required:    true
														type: float: {}
													}
													min: {
														description: "The smallest observed value."
														required:    true
														type: float: {}
													}
													sum: {
														description: "The sum of the observed values."
														required:    true
														type: float: {}
													}
												}
											}
										}
									}
								}
							}
						}
					}
				}

				aggregated_summary: {
					description: """
						Similar to a histogram, a summary samples
						observations (usually things like request
						durations and response sizes). While it also
						provides a total count of observations and a
						sum of all observed values, it calculates
						configurable quantiles over a sliding time
						window.
						"""
					required: false
					type: object: {
						examples: []
						options: {
							count: {
								description: "The total number of values contained within the summary."
								required:    true
								type: uint: {
									examples: [54]
									unit:     null
								}
							}
							quantiles: {
								description: "The set of observations. Each observation is an object with a `quantile` (float, where 0 ≤ quantile ≤ 1) and the `value` (float) at that quantile."
								required:    true
								type: array: items: type: object: {
									examples: []
									options: {
										quantile: {
											description: "The quantile, where 0 ≤ quantile ≤ 1."
											required:    true
											type: float: {
												examples: [0.1, 0.5, 0.75, 1.0]
											}
										}
										value: {
											description: "The value at this quantile."
											required:    true
											type: float: {
												examples: [2.1, 4.68, 23.02, 120.1]
											}
										}
									}
								}
							}
							sum: {
								description: "The sum of all values contained within the summary."
								required:    true
								type: float: {
									examples: [1.0, 10.0, 25.0, 100.0]
								}
							}
						}
					}
				}

				tags: {
					description: "The metric tags, represented as a mapping of tag names to either a single value or a list of values, where each value is either a string or `null`."
					required:    false
					type: object: {
						examples: [
							{
								"host":        "my.host.com"
								"instance_id": "abcd1234"
							},
						]
						options: {
							"*": {
								description: "A mapping of tag names to either a single value or a list of values, where each value is either a string or `null`."
								required:    false
								type: "*": {}
							}
						}
					}
				}

				"timestamp": {
					description: "The metric timestamp; when the metric was created."
					required:    false
					type: timestamp: {}
				}
			}
		}
	}

	trace: {
		description: """
			A Vector trace event is a vendor agnostic trace representation.
			It is similar to a Vector log event but it contains a list of spans
			"""
		required: false
		type: object: {
			examples: [
				{
					"start_time": "2022-01-01T14:54:15+00:00"
					"end_time":   "2022-01-01T14:54:16+00:00"
					spans: [
						{
							"resource":  "operations.of.interest"
							"span_id":   6117722358867084000
							"parent_id": 0
						},
					]
				},
			]
			options: {
				"*": {
					description: "An arbitrary set of key/value pairs."
					required:    false
					type: "*": {}
				}
				spans: {
					description: "The list of spans."
					required:    true
					type: array: items: type: object: options: {}
				}
			}
		}
	}
}
