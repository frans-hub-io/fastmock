# Release notes

## 0.2.0

- **One set of redaction rules.** The journal, the callbacks list, generated stubs, stubs shown to viewers, contract-test
  excerpts, the audit log, logs and trace spans mask the same names and values, now also in nested form fields, camel
  case header names, URLs with user names or fragments, `Location` and documents inside string values. See
  [Security: redaction](operations/security.md#redaction).
- **Sign-in.** Each client has a share of the token requests to the identity provider. A user name belongs to the
  provider account that used it first, until an administrator releases it. See
  [User names belong to one account](operations/access-control.md#user-names-belong-to-one-account).
- **Managed tokens** have limits per creator, per space and in total, and the tokens of one creator can be listed and
  revoked together. See [Managed tokens](operations/access-control.md#managed-tokens).
- **Journal searches** share the scan slots between callers and spaces and are ended by
  `FASTMOCK_JOURNAL_SCAN_TIMEOUT` everywhere.
- **Mail view.** The message frame of the web UI has its own content security policy, and remote images of every
  element are blocked until you ask for them.
- **Memory follows the container limit.** Open requests, gRPC calls, WebSocket sessions and mail sessions share one
  budget, a quarter of the memory limit; one client address gets at most half of it. Work that finds no room for
  10 seconds is refused (`503`, `RESOURCE_EXHAUSTED`, close code `1013`, SMTP `452`). The journal, mail and captured
  messages in memory mode have their own parts. New settings: `FASTMOCK_MEMORY_LIMIT_BYTES`,
  `FASTMOCK_JOURNAL_QUEUE_BYTES`, `FASTMOCK_MAIL_MEMORY_BYTES`. The chart refuses values that do not fit
  `resources.limits.memory`. See [Configuration](operations/configuration.md#memory-and-connections).
- **Connection limits** in total and per client address on the data and admin ports (`FASTMOCK_MAX_CONNECTIONS`,
  `FASTMOCK_ADMIN_MAX_CONNECTIONS`, `..._PER_IP`), request headers up to 64 KiB (`FASTMOCK_MAX_HEADER_BYTES`), and
  `FASTMOCK_PROXY_CIDRS` for load balancers in front. New metrics `fastmock_connections` and
  `fastmock_connections_refused_total`.
- **Journal size.** `FASTMOCK_JOURNAL_MAX_BYTES` bounds the journal in bytes: in memory mode an eighth of the memory
  limit, shared fairly between spaces; with PostgreSQL 4 GiB per space.
- **Mail logins.** Failed logins are counted per client address and user together. Clients that logged in before keep
  access while another address is refused, and managed tokens are never blocked.
- **YAML** of imports, access files and `MockApi` resources may expand to a bounded number of values and bytes of
  text. The operator reconciles at most eight resources of a kind at a time.
- **Operator: Secrets for one purpose.** The annotations `fastmock.franshub.io/allowed-fields` and
  `fastmock.franshub.io/allowed-issuers` on a Secret limit which field of a `FastMock` may use it and which OIDC
  issuer may receive it. A missing Secret or ConfigMap is reported like an unlabelled one.
- **Images and releases.** The charts and the operator use `docker.io/franshub/...` by default, base images are
  pinned by digest, and a release needs a commit on `main` and never replaces a version published from another commit.
- **Helm.** New values `limits.maxConnections`, `limits.maxConnectionsPerIp`, `limits.maxHeaderBytes`,
  `limits.proxyCidrs`, `grpc.reflection`, `journal.maxBytes`, `mail.limits.memoryBytes`; the install notes tell when
  the ports are open to the whole cluster or the operator works cluster-wide.
- **Fixed.** A Kafka fetch with more records than one read takes no longer skips the rest.
- **Fixed.** Kafka capture waits longer between attempts when a source fails right after it connected.

### Upgrading

The database migration only adds the table `fm_oidc_identities`; grant it to the server user if you grant rights per
table. Objects and sessions of 0.1.2 stay valid. Check these stricter defaults:

- `FASTMOCK_CALLBACK_DENIED_CIDRS` **adds** ranges to the built-in ones and no longer replaces them. If you set it to
  open a built-in range, for example loopback on a developer machine, set
  `FASTMOCK_CALLBACK_OPEN_BUILTIN_CIDRS=127.0.0.0/8,::1/128` instead. Three IPv6 ranges are new in the built-in list
  (`::/96`, `::ffff:0:0:0/96`, `fec0::/10`).
- With OIDC, a user name is tied to the `sub` of its first sign-in or bearer JWT after the upgrade, and tokens without
  `sub` are refused. With pairwise subjects set `FASTMOCK_OIDC_PAIRWISE_SUBJECTS=true`, with a provider whose `sub`
  changes set `FASTMOCK_OIDC_BIND_IDENTITY=false`.
- `GET /metrics` no longer carries the labels `stub`, `space` (mail), `rule` and `method` (gRPC). Dashboards and alerts
  that use them need `FASTMOCK_METRICS_NAMES=true`.
- `POST /__admin/tokens` answers `409` or `429` above the limits of managed tokens (5000 active, 1000 per creator and per
  space, 500 per creator and hour by default).
- Behind a proxy, set `FASTMOCK_ADMIN_TRUSTED_PROXIES` so that the sign-in tells clients apart.
- With PostgreSQL the journal keeps at most 4 GiB per space. The first sweep after the upgrade deletes the oldest entries above
  it; raise `FASTMOCK_JOURNAL_MAX_BYTES` before the upgrade to keep more.
- The stricter defaults of the charts are in [Helm: upgrade notes](operations/helm.md#upgrade-notes).

## 0.1.2

Published as `franshub/fastmock:0.1.2` and `franshub/fastmock-operator:0.1.2` for `linux/amd64` and `linux/arm64`.
Helm charts: `fastmock` 0.4.2 and `fastmock-operator` 0.3.2.

- **New look of the web UI.** Colours, type, the product mark and icons follow the new FransHub design, in the dark and
  the light theme. Screens, addresses and settings stay where they were.
- **Documentation.** [Web UI](guide/ui.md) shows the main screens.

### Upgrading

0.1.2 is a drop-in replacement for 0.1.1: no database migrations, no changed settings and no changed chart values.

## 0.1.1

Published as `franshub/fastmock:0.1.1` and `franshub/fastmock-operator:0.1.1` for `linux/amd64` and `linux/arm64`.
Helm charts: `fastmock` 0.4.1 and `fastmock-operator` 0.3.1, now also in the OCI registry
`oci://ghcr.io/frans-hub-io/charts`. This is a patch release: a dependency update with security fixes, a fix for the
`fastmock` chart on recent Helm versions, and documentation corrections.

Highlights:

- **Security fix through a dependency update.** serde_json 1.0.157 and serde 1.0.230 fix RUSTSEC-2026-0649,
  RUSTSEC-2026-0650 and RUSTSEC-2026-0659. Other updates: h2 0.4.21, mail-parser 1.0.3, clap 4.6.10, anyhow
  1.0.105, ipnet 2.12.3 and the npm dependencies of the web UI.
- **Helm chart schema.** The values schema of the `fastmock` chart listed `"5"` and `5` in one enum for
  `messaging.mqtt.version`, which Helm 3.18 to 3.21 and 4.0 to 4.2 reject as an invalid schema, so
  `helm install`, `helm template` and `helm lint` failed with them. The value takes `"5"`, `"3.1.1"` or `5` as
  before, and CI now renders both charts with Helm 3.18 to 4.3. See [Helm chart](operations/helm.md).
- **Charts in an OCI registry.** Install with
  `helm install fastmock oci://ghcr.io/frans-hub-io/charts/fastmock --version 0.4.1`, or from a clone of the
  `v0.1.1` tag. The charts are signed with cosign and carry build provenance like the images, and each release now
  has a GitHub release. See [Helm chart](operations/helm.md) and
  [Verifying published images and charts](operations/security.md#verifying-published-images-and-charts).
- **Build information.** `GET /__admin/version` of the release images reports the commit in `gitSha` (it was
  `null`), and `fastmock --help` describes every command. See [Admin API](guide/admin-api.md).
- **Web UI.** Counts of one use the singular (`1 request`, `Showing 1 entry`).
- **Documentation.** Getting started installs the published charts and runs the Compose example from the
  published image; [Importing](guide/importing.md) describes what OpenAPI request validation checks and what the
  `400` answer contains, with an example document; corrections to [Kafka](guide/kafka.md) topic creation and to
  [MQTT and AMQP](guide/mqtt-amqp.md) (the RabbitMQ `guest` user); the Admin API reference opens in the dark
  scheme like the rest of the site.

### Upgrading

0.1.1 is a drop-in replacement for 0.1.0: no database migrations, no changed settings and no changed chart values.
Upgrade the image, or the charts to `fastmock` 0.4.1 and `fastmock-operator` 0.3.1 (see the
[Helm upgrade notes](operations/helm.md#upgrade-notes)). From an older version, read the [0.1.0](#010) section
first.

## 0.1.0

Published as `franshub/fastmock:0.1.0` and `franshub/fastmock-operator:0.1.0` for `linux/amd64` and `linux/arm64`.
Helm charts: `fastmock` 0.4.0 and `fastmock-operator` 0.3.0. This is the first stable release.

FastMock is an API mock server for test environments. It mocks HTTP, HTTPS with mTLS, gRPC, GraphQL, SOAP,
WebSocket and Server-Sent Events, publishes Kafka, MQTT and AMQP messages, captures the messages an application
publishes so tests can wait for and verify them, and sends durable, signed callbacks with retries. State lives in
PostgreSQL and Valkey, so any number of replicas share stubs, scenarios, the journal and the callback queue. It runs
as a single binary or container, as a Helm release, or through a Kubernetes operator.

Highlights since the first development release:

- **Messaging.** MQTT and AMQP publishing, AsyncAPI mocks and message capture from Kafka, MQTT and AMQP, with
  per-space allow-lists. See [MQTT and AMQP](guide/mqtt-amqp.md) and [Message capture](guide/message-capture.md).
- **MCP.** Mock MCP servers, and MCP access to the admin API for coding agents. See
  [Mock MCP servers](guide/mock-mcp-servers.md) and [MCP for coding agents](guide/mcp.md).
- **Access and egress.** Spaces with roles, tokens, egress lists and stub secrets; one egress policy for every
  outbound call. See [Access control](operations/access-control.md).
- **Journal and imports.** The request journal with trace ids and injected faults; imports from WireMock,
  MockServer, OpenAPI, AsyncAPI, Postman, HAR, WSDL, GraphQL and Microcks. See [Verification](guide/verification.md)
  and [Importing](guide/importing.md).
- **Deployment.** A Helm chart and an operator with namespace-scoped RBAC and static, non-root images. See
  [Helm chart](operations/helm.md) and [Operator](operations/operator.md).

It contains no changes beyond 0.1.0-rc.1 except documentation (the Helm notes on reaching the admin port through the
NetworkPolicy).

### Upgrading

Upgrading from 0.1.0-rc.1 needs no action. From an older version, read the [0.1.0-rc.1](#010-rc1) section and the
[Helm upgrade notes](operations/helm.md#upgrade-notes).

## 0.1.0-rc.1

Published as `franshub/fastmock:0.1.0-rc.1` and `franshub/fastmock-operator:0.1.0-rc.1` for `linux/amd64` and
`linux/arm64`. Helm charts: `fastmock` 0.4.0 and `fastmock-operator` 0.3.0. This is a release candidate.
Read the [Helm upgrade notes](operations/helm.md#upgrade-notes) before you upgrade.

### New

- **Egress lists per space.** A space in the access file can list the hosts, address ranges and ports that FastMock
  may call on behalf of its stubs (`egress.hosts`, `egress.cidrs`, `egress.ports`). The list applies to HTTP and
  gRPC proxy stubs, callbacks, contract tests and mail provider webhooks of the space, on top of the server-wide
  egress policy. See [Access control: egress lists](operations/access-control.md#egress-lists).
- **Stub secrets per space.** `stubSecrets` of a space binds names from `FASTMOCK_STUB_SECRETS` to the spaces
  that list them. See [Callbacks: HMAC signatures](guide/callbacks.md#hmac-signatures).
- **Contract secrets bound to scheme and port.** `FASTMOCK_CONTRACT_SECRETS` accepts `host:port`, `https://host`
  and `https://host:port` targets besides host names. See
  [Contract testing](guide/contract-testing.md#secrets-and-redaction).
- **Operator in namespace scope.** The `fastmock-operator` chart (0.3.0) has `rbac.scope: namespace` with
  `watchNamespaces`: the operator gets a Role and RoleBinding in the watched namespace and no ClusterRole. See
  [Operator: namespace scope](operations/operator.md#namespace-scope).

### Changed

- **Callback hosts from templates.** A callback whose scheme, host or port comes from a template (for example
  `{{request.json.callbackUrl}}`) reaches private, shared, loopback and link-local addresses only when its host is
  listed in `FASTMOCK_CALLBACK_ALLOWED_HOSTS`. The resolved address is checked at connection time. Callback URLs
  written out in the stub behave as before. See
  [Callback URLs from the request](guide/callbacks.md#callback-urls-from-the-request).
- **Plugin callbacks.** `PluginContext::schedule_callback` treats the URL as taken from the request, with the same
  rule for private addresses; `schedule_static_callback` is new for URLs from the plugin's settings. See
  [Plugins](guide/plugins.md#callbacks-state-and-secrets).
- **Callback loops.** Callbacks carry the hop counter `x-fastmock-proxy-hops` like proxied requests, and a request
  that already went through 3 FastMock hops schedules no callbacks (`callback loop`). The header can no longer be
  set in stub callback or proxy headers.
- A callback whose host resolves only to denied addresses now fails at once with
  `blocked by egress policy: ...` and is counted as `result="blocked"`, instead of being retried as a connection
  error.
- **Images.** Both images run on `gcr.io/distroless/static-debian13:nonroot` with statically linked (musl)
  binaries, and the binaries embed their dependency list (`cargo auditable`), which image scanners read.

### Upgrading

- One PostgreSQL migration adds two columns with defaults to `fm_outbox` (`templated_host`, `hops`). Older replicas
  keep working during a rolling update; callbacks they schedule are treated as having a static host.
- Callbacks that take their whole URL or host from the request and go to services on private addresses need these
  hosts in `FASTMOCK_CALLBACK_ALLOWED_HOSTS` (for example `*.svc.cluster.local`). Without the list such callbacks
  now fail with `blocked by egress policy: the host ... comes from a template ...`.
- Plugins whose callbacks go to private addresses taken from their settings switch to
  `schedule_static_callback`; callbacks to URLs from the request need their hosts in
  `FASTMOCK_CALLBACK_ALLOWED_HOSTS` like stub callbacks.
- Access files, `FASTMOCK_STUB_SECRETS` and `FASTMOCK_CONTRACT_SECRETS` keep working unchanged: spaces without
  `egress` or `stubSecrets` behave as before, and contract secrets bound to host names match any scheme and port.
- Stubs of a space that reference a secret reserved by another space's `stubSecrets` are refused when saved; such
  stubs stored earlier fail their callbacks with `secret ... is not configured or not available to this space`.
- The images no longer contain glibc: images built `FROM` them that add dynamically linked programs need another
  base.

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
