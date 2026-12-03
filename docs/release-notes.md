# Release notes

## 0.1.0-dev16

Published as `franshub/fastmock:0.1.0-dev16` and `franshub/fastmock-operator:0.1.0-dev16` for `linux/amd64` and
`linux/arm64`. Helm charts: `fastmock` 0.3.0 and `fastmock-operator` 0.2.0. This is a development release.

### New

- **Journal by trace id.** `traceId` filters the request journal by W3C trace id (or a whole `traceparent`
  value) through an index, in the admin API, the MCP tool `find_requests` and the Java client. See
  [Find a trace](guide/verification.md#find-a-trace).
- **Injected faults in the journal.** Entries carry `fault` when FastMock delayed or broke the response on purpose
  (stub delays and faults, chunked dribble, global delays, chaos rules). The journal UI shows it. See
  [Injected faults](guide/verification.md#injected-faults).

### Changed

- **Shared platform crates.** Managed token lookups, OIDC token validation, redaction of secrets, the TLS
  configuration of the listeners, security headers and the telemetry set-up now come from the shared
  [FransHub platform](https://github.com/frans-hub-io/franshub-platform) crates, which FastProof uses too.
  The move changes no configuration, access files, permissions, token formats, admin API, UI or database
  schema.
- `/metrics` also exports the standard process metrics on Linux (`process_cpu_seconds_total`,
  `process_resident_memory_bytes`, `process_virtual_memory_bytes`, `process_open_fds`,
  `process_start_time_seconds`).
- Admin API and UI responses also carry `Cross-Origin-Opener-Policy: same-origin`.

### Upgrading

- Two PostgreSQL migrations run: a nullable `fault` column on `fm_journal` and an index on `trace_id` built with
  `CREATE INDEX CONCURRENTLY`, so replicas keep writing while it builds. Older replicas keep working during a rolling
  update; they do not record `fault`.
- The Java client's `RecordedRequest` record has a new last component, `fault`; the previous constructor still
  works (with no fault).
- Nothing else to change. Existing environment variables, access files, static tokens,
  managed `fm_` tokens, OIDC sessions in Valkey and audit events keep working; a test starts this version on a
  database created by 0.1.0-dev15 and signs in with the tokens and the session stored there.
- Building from source: Cargo fetches the platform crates from GitHub at the commit pinned in `Cargo.toml`, as it
  fetches other dependencies. Offline builds need them vendored as well (`cargo vendor`). Plugin crates that
  depend on `fastmock-server` through Git keep working; plugins that called the removed internal JWT or redaction
  helpers directly now use the platform's (`franshub_oidc`, `franshub_redact`).

## 0.1.0-dev15

Published as `franshub/fastmock:0.1.0-dev15` and `franshub/fastmock-operator:0.1.0-dev15` for `linux/amd64` and
`linux/arm64`. Helm charts: `fastmock` 0.3.0 and `fastmock-operator` 0.2.0. This is a development release.

### New

- **Per-space capture allow-lists.** A space in the access file can narrow what its message capture sources may
  read with `capture.kafkaTopics`, `capture.mqttTopics` and `capture.amqpExchanges`, so teams that share one broker
  login can each read only their own destinations. See
  [Message capture](guide/message-capture.md#allow-lists-per-space).
- **gRPC proxy and record.** A stub can forward gRPC calls (unary and streaming) to a real service, with optional
  client certificates for upstreams that require mTLS, and a recording can turn gRPC calls into stubs. See
  [gRPC](guide/grpc.md#proxying-and-recording) and [Recording](guide/recording.md#grpc-calls).
- **AMQP SASL EXTERNAL.** FastMock can authenticate to RabbitMQ with its client certificate instead of a password
  (`FASTMOCK_AMQP_SASL_MECHANISM=EXTERNAL`). See [MQTT and AMQP](guide/mqtt-amqp.md).
- **Java client capture.** The Java client lists and manages capture sources and finds, waits for and verifies
  captured messages. See [Java client](guide/java-client.md).
- **Avro over MQTT and AMQP.** Messages published to MQTT and AMQP can carry Avro payloads with a Schema Registry
  schema, as for Kafka, and capture decodes Avro bodies from all three protocols.
- **MQTT shared subscriptions.** The documentation explains how to test applications that read through
  `$share/...` subscriptions and why capture does not join a shared group.

### Hardening

- Proxied gRPC calls are bounded in number, memory and duration, and loops through FastMock proxies are stopped.
- The gRPC client certificate is presented only to the upstreams you list and only for proxy stubs of the global area.
- Capture ids are issued by the server, and capture sources are checked against the allow-lists of their space.
- Templated Avro destinations need an explicit subject, the schema cache is bounded and decoding limits the memory a
  message can request.
- The Java client no longer includes message payloads in error messages.

### Upgrading

See the [Helm upgrade notes](operations/helm.md#upgrade-notes). The release adds no database migration.
