package metadata

generated: components: sinks: postgres: configuration: {
	acknowledgements: {
		description: """
			Controls how acknowledgements are handled for this sink.

			See [End-to-end Acknowledgements][e2e_acks] for more information on how event acknowledgement is handled.

			[e2e_acks]: https://vector.dev/docs/architecture/end-to-end-acknowledgements/
			"""
		required: false
		type:     _schemaDefinitions["vector_core::config::AcknowledgementsConfig"]
	}
	batch: {
		description: """
			Event batching behavior.

			Note that as PostgreSQL's `jsonb_populate_recordset` function is used to insert events,
			a single event in the batch can make the whole batch to fail. For example, if a single event within the batch triggers
			a unique constraint violation in the destination table, the whole event batch will fail.

			To skip rows that violate a unique constraint without failing the batch, set `on_conflict` to `do_nothing`.

			For other kinds of constraint violations, [triggers](https://www.postgresql.org/docs/current/sql-createtrigger.html)
			on constraint violations can be defined at a database level to change the behavior of the insert operation on specific tables.
			Alternatively, setting `max_events` batch setting to `1` will make each event to be inserted independently,
			so events that trigger a constraint violation will not affect the rest of the events.
			"""
		required: false
		type:     _schemaDefinitions["vector::sinks::util::batch::BatchConfig<vector::sinks::util::batch::RealtimeSizeBasedDefaultBatchSettings>"]
	}
	do_update_option: {
		description: "DoUpdate-specific options"
		required:    false
		type: object: options: {
			order_columns: {
				description: """
					Column(s) to use to determine the order events should be ordered
					when upserting.
					"""
				required: true
				type: array: items: type: object: options: "*": {
					description: "Direction to order the column in."
					required:    true
					type: string: enum: {
						ascending: """
																						Order the column in ascending order.

																						This is the default.
																						"""
						descending: "Order the column in descending order."
					}
				}
			}
			primary_keys: {
				description: """
					Column(s) part of the table's primary key.

					This parameter is vulnerable to SQL injection attacks as it
					is used directly in an SQL query and cannot be injected as a
					parameter to a prepared statement. Only use trusted inputs/values
					for this field.

					**Note**: If a column name needs to be quoted, you must place
					double quotes around the column name here.
					"""
				required: true
				type: string: {}
			}
			update_columns: {
				description: """
					Column(s) to update when an insert conflicts with a table's
					primary key.

					This parameter is vulnerable to SQL injection attacks as it
					is used directly in an SQL query and cannot be injected as a
					parameter to a prepared statement. Only use trusted inputs/values
					for this field.

					**Note**: If a column name needs to be quoted, you must place
					double quotes around the column name here.
					ex: "\\"column name\\""
					"""
				required: true
				type: string: {}
			}
		}
	}
	endpoint: {
		description: """
			The PostgreSQL server connection string. It can contain the username and password.
			See [PostgreSQL documentation](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-CONNSTRING) about connection strings for more information
			about valid formats and options that can be used.
			"""
		required: true
		type: string: {}
	}
	on_conflict: {
		description: "How the sink handles rows that violate a unique or exclusion constraint on insert."
		required:    false
		type: string: {
			default: "error"
			enum: {
				do_nothing: """
					Skip rows that conflict with an existing row and insert the rest of the batch.

					This appends `ON CONFLICT DO NOTHING` to the insert statement. Skipped rows are reported
					as intentionally discarded events.

					PostgreSQL rejects this statement on a table that has a `DEFERRABLE` unique or exclusion
					constraint, even when no row conflicts. Keep the default for such tables.
					"""
				do_update: """
					Upserts rows on conflict with an existing row and insert the rest of the batch.

					When an event's insert conflicts with a table's primary key,
					an update will be performed instead of an insert.

					**Note**: This only handles **primary key conflicts**. Other
					constraint violations when inserting will cause an error and
					fail the entire batch.

					**Note**: If multiple events in a single batch will update the
					same row, only the first event will be used to update the row
					base on your upsert.order_column(s). To handle this behavior
					yourself, use a *dedupe* transform long enough for the sink's
					batch size.
					"""
				error: """
					Fail the whole batch when any row conflicts with an existing row.

					This is the default.
					"""
			}
		}
	}
	pool_size: {
		description: """
			The postgres connection pool size. See [this](https://docs.rs/sqlx/latest/sqlx/struct.Pool.html#why-use-a-pool) for more
			information about why a connection pool should be used.
			"""
		required: false
		type: uint: default: 5
	}
	request: {
		description: """
			Middleware settings for outbound requests.

			Various settings can be configured, such as concurrency and rate limits, timeouts, and retry behavior.

			Note that the retry backoff policy follows the Fibonacci sequence.
			"""
		required: false
		type:     _schemaDefinitions["vector::sinks::util::service::TowerRequestConfig"]
	}
	table: {
		description: """
			The table that data is inserted into. This table parameter is vulnerable
			to SQL injection attacks as Vector does not validate or sanitize it, you must not use untrusted input.
			This parameter will be directly interpolated in the SQL query statement,
			as table names as parameters in prepared statements are not allowed in PostgreSQL.
			"""
		required: true
		type: string: {}
	}
}
