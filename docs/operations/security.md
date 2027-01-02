# Security

FastMock runs in test environments next to real services, receives traffic that may contain real credentials,
and sends requests into internal networks. It is built to be safe by default there. This page describes the
security model and how to harden a deployment. To report a vulnerability, see [SECURITY.md](https://github.com/frans-hub-io/fastmock/blob/main/SECURITY.md).

- [Model](#model)
- [Admin tokens and roles](#admin-tokens-and-roles)
- [Managed tokens](#managed-tokens)
- [Rotating tokens](#rotating-tokens)
- [Browsers, origins and the UI](#browsers-origins-and-the-ui)
- [TLS and mTLS](#tls-and-mtls)
- [Storage connections](#storage-connections)
- [Egress policy](#egress-policy)
- [Secrets](#secrets)
- [Redaction](#redaction)
- [Template sandbox](#template-sandbox)
- [Resource limits](#resource-limits)
- [Mail](#mail)
- [Audit log](#audit-log)
- [Containers and Kubernetes](#containers-and-kubernetes)
- [Supply chain](#supply-chain)
- [Hardening checklist](#hardening-checklist)

## Model

| Principle | How |
|---|---|
| The system under test cannot change its mocks | Mocks and the control plane are on different ports; no admin route exists on the data port. |
| Every control-plane call is authenticated | Bearer tokens bound to roles (sets of permissions), compared as SHA-256 hashes in constant time. There is no anonymous mode except an explicit local-development switch. |
| Security settings are not runtime state | Static tokens, roles, spaces, bindings, origins, egress policy, secrets, storage and listeners come from the environment at start-up and cannot be changed through the API or the UI. Managed tokens are the exception: they can be created through the API, but never with more permissions than their creator, and they always expire. |
| Mock definitions are data, never code | Templates are a closed language without file, environment, secret or network access; imports never execute anything. |
| Outgoing traffic follows one policy | Callbacks, proxy stubs and recording use one HTTP client with one egress policy. |
| What is stored is masked | Secrets in headers, query strings and bodies are masked before they reach the journal, the callbacks API, the UI or logs. |
| Every input is bounded | Sizes, counts, nesting depth, regex size, template output and time are limited. |
| Every change is audited | Admin changes are recorded with principal, principal kind, role, space, action and details. |

The data plane is intentionally unauthenticated: it imitates other services, and those services' credentials
are part of what the mocks match on. Restrict who can reach it with network policies.

## Admin tokens and roles

Tokens are random strings; FastMock stores only their SHA-256 hash:

```sh
fastmock hash-token --generate      # new token: prints "token: fm_..." and "hash:  ..."
fastmock hash-token 'existing-token'  # prints only the hex hash, ready for a token entry
```

Configure entries as `name:role:sha256hex` in `FASTMOCK_ADMIN_TOKENS` or, preferably, one per line in the file
named by `FASTMOCK_ADMIN_TOKENS_FILE` (the Helm chart and the operator mount it from a Secret). The `name`
appears in the audit log, logs and `GET /__admin/info`, so give every client its own token: `ci-payments`,
`ops-alice`, `grafana`.

| Role | May |
|---|---|
| `viewer` | Read everything: stubs (with credentials masked, see [Redaction](#redaction)), journal, callbacks, scenarios, key-value entries, imports, recordings, plugins, info, contract-test verdicts; run read-only queries such as request counts and near-miss analysis. |
| `editor` | Everything a viewer may, plus every change a test makes: stubs, imports, journal and callback cleanup, scenario states, key-value entries, chaos rules, recordings, gRPC descriptors, plugin admin calls. |
| `admin` | Everything, plus deleting all stubs at once, `POST /__admin/reset`, reading the audit log and the access configuration (`GET /__admin/access`), and starting contract tests that send server-side secrets (`secretHeaders`, the global permission `contracts:secrets`; an `admin` bound only in spaces does not get it). |

The roles are sets of permissions; custom roles, spaces and space-limited bindings come from the access file
([Access control](access-control.md)). Without it, `GET` and `HEAD` need `viewer`, other methods `editor`, unless an endpoint says otherwise (the
[Admin API](../guide/admin-api.md) lists the role of each endpoint). Responses: `401 {"error":"unauthorized","details":[]}`
with `WWW-Authenticate: Bearer` for a missing or wrong token, `403 {"error":"forbidden","details":["requires role editor"],"required":"editor"}`
for a role that is too low (principals with custom roles or space bindings get the missing permission in `required`
instead, for example `"required":"files:read"`). With an access file or OIDC configured, every `403` has this
`forbidden` shape ([Access control: errors](access-control.md#errors)). Static and managed tokens longer than 512
characters are rejected without hashing; bearer JWTs follow their own limits
([Access control: bearer JWTs](access-control.md#bearer-jwts-on-the-admin-api)).

Editors can change everything that tests change, including which callbacks go where (within the egress policy).
Give `editor` to automated test clients and the people who maintain mocks, `viewer` to dashboards and readers,
`admin` to operators. Teams that share one instance and must not affect each other get [spaces](access-control.md#spaces):
tokens bound to a space see and change only that space's stubs, journal, state, files, callbacks and contract
tests. Give each space the `pathPrefixes` or `hosts` of its traffic ([ownership](access-control.md#ownership-of-the-data-plane)):
its stubs then stay inside them, and requests there are answered only by its own and global stubs. Teams that need separate
recordings, chaos rules, gRPC descriptors or Kafka settings still need separate FastMock instances (the
[operator](operator.md) makes that cheap). Body files in the global area are shared with every space, because
stubs fall back to them ([Spaces](access-control.md#spaces)): keep a team's files in the team's space, and keep
only files meant for every team in the global area.

`FASTMOCK_AUTH_DISABLED=true` turns authentication off for a laptop. The server logs a warning, and the operator
refuses the variable. [Managed tokens](#managed-tokens) cannot be created or revoked in this mode.

## Managed tokens

[Managed tokens](access-control.md#managed-tokens) are created through `POST /__admin/tokens` and need no restart.
Their life cycle:

| Stage | What happens |
|---|---|
| Creation | Only a caller holding `tokens:write` and every permission of the requested role in each requested scope can create one; a caller bound to spaces cannot create a global token. The value (`fm_` and 64 random hex digits) is returned once; only its SHA-256 hash is stored. Name, role, scopes and expiry are audited (`token.create`), the value never. |
| Use | Static tokens are checked first; a value in the managed format is then looked up by hash. Each replica caches lookups for at most 10 seconds. The last use is recorded at most once per minute. |
| Expiry | Mandatory: by default 90 days, or `FASTMOCK_TOKENS_MAX_DAYS` when lower; at most `FASTMOCK_TOKENS_MAX_DAYS` (365 by default). A token created by a managed token never outlives its creator. Checked on every request; expired tokens get `401` with `"details":["token expired"]` and count as `fastmock_admin_auth_failures_total{reason="expired"}`. |
| Revocation | `DELETE /__admin/tokens/{id}` by a caller with `tokens:write` in every scope of the token, or by the token itself. Effective at once on the replica that handled it and within 10 seconds on all others. Revoking a token also revokes the tokens it created. Audited as `token.revoke`; later uses count as `reason="token"`. |
| Limits | `FASTMOCK_TOKENS_MAX_ACTIVE`, `_PER_CREATOR`, `_PER_SPACE` and `_PER_HOUR` bound how many tokens there are and how fast they are created ([Access control](access-control.md#managed-tokens)). |
| Clean-up | Revoked and expired tokens stay visible for 90 days (the newest 5000 of them), then they are deleted. |

Prefer managed tokens with short lifetimes for CI pipelines and people, scoped to the spaces they work in; keep
static tokens for the few clients that must survive a database loss (the operator, monitoring). In memory mode
managed tokens are lost on restart. Tokens created by an SSO user keep working after the user leaves or loses
its groups, and tokens created with a static token keep working after its entry is removed. The token list shows
the creator: revoke the tokens of a person or of a static token with `DELETE /__admin/tokens?createdBy=<name>` as
part of off-boarding and of token rotation. Watch
`fastmock_api_tokens_active` (a cluster-wide count, read it with `max`) for tokens piling up.

## OIDC sign-in

With [OIDC sign-in](access-control.md#oidc-sign-in-and-bearer-jwts) people use the UI with their identity provider
account, and their groups decide what they may do. Design points:

- **No tokens in the browser.** The admin port runs the authorization code flow itself (backend for frontend)
  with `state`, `nonce` and PKCE S256 and a confidential client. The browser holds only an opaque session cookie
  (`__Host-fastmock_session`: `Secure`, `HttpOnly`, `SameSite=Lax`, host-only). The session record in the hot
  store is keyed by the SHA-256 of the cookie value, so a copy of Valkey does not contain usable cookies.
- **Login integrity.** Each `state` is single-use and expires after 10 minutes; a login cookie ties the callback
  to the browser that started the login (no login CSRF); `return` accepts only relative paths under `/ui/` (no
  open redirect). Starting a login stores nothing. A code is exchanged only after the login cookie was opened with
  its `state`, and each client has a share of the exchanges a replica runs at a time, so unfinished sign-ins of one
  client do not hold up the others. Behind a proxy, set `FASTMOCK_ADMIN_TRUSTED_PROXIES` to its addresses so that
  clients are told apart.
- **Token validation.** Signatures are checked against the provider's JWKS with RS256, PS256, ES256 or EdDSA only;
  `none`, HMAC and `crit` headers are rejected, so a public key can never be used as an HMAC secret. `iss`, `aud`,
  `azp`, `exp`, `nbf`, `iat` and `nonce` are checked with 60 seconds of skew. Unknown key ids trigger at most one
  JWKS refresh per minute. Bearer JWTs on the admin API need their own audience (`FASTMOCK_OIDC_API_AUDIENCE`,
  different from the client id), and tokens carrying a `nonce` (ID tokens) are not accepted there.
- **Stable user identifiers.** Bind users by `sub` (or `oid` with Entra ID) rather than by `preferred_username`
  or `email`; with `email`, sign-in requires `email_verified: true`
  ([choosing the username claim](access-control.md#choosing-the-username-claim)). A user name belongs to the
  provider account (`sub`) that signed in with it first, until an administrator releases it.
- **CSRF.** Cookie-authenticated changes need `X-FastMock-Request: 1`, which a cross-site page cannot send without
  a CORS preflight that the admin port never grants, on top of the `Origin` check.
- **No implicit access.** A user without a binding gets no session (and `403` with a bearer JWT); there is no
  default viewer role.
- **Separate host names.** Serve the admin UI on its own host name, not on the host name of the mock port:
  browsers do not separate cookies by port. FastMock also removes its session and login cookies from data-plane
  requests before matching.
- **Egress.** Provider calls go only to the issuer host and `FASTMOCK_OIDC_ALLOWED_HOSTS`, through a dedicated
  client with timeouts, a response size limit, no redirects elsewhere and none at all on the token endpoint call. A discovery document pointing elsewhere
  stops the start.
- **Logs and audit.** `auth.login`, `auth.login_failed` (with the reason) and `auth.logout` are audit events.
  Authorization codes, tokens, session ids, the client secret and the PKCE verifier are never logged.
- **Session lifetime.** Logging out deletes the session on every replica at once. A session keeps the groups
  captured at sign-in until its idle or absolute expiry, so set `FASTMOCK_OIDC_SESSION_IDLE` and
  `FASTMOCK_OIDC_SESSION_TTL` to how quickly group changes at the provider must take effect. Bearer JWTs are
  accepted until their `exp`; keep the provider's access token lifetime short for clients that call the admin API.

## Rotating tokens

Managed tokens rotate without a restart: create the new token, switch the client, revoke the old one. Static
token files are read at start-up. To rotate without downtime:

1. Add an entry for the new token next to the old one (`ci-payments-2026q4:editor:<new hash>`).
2. Roll the pods. With Helm: update the Secret, then `kubectl rollout restart deploy/<fullname>` (pods are
   replaced one by one, the old token keeps working). With the operator: update the Secret referenced by
   `adminTokensSecret`; the operator notices the change and rolls the Deployment.
3. Switch the clients to the new token.
4. Remove the old entry and roll again. Managed tokens that were created with the old token stay valid; list them
   with `GET /__admin/tokens?createdBy=<entry name>` and revoke them with `DELETE` on the same address when they
   should end too.

`fastmock_admin_auth_failures_total{reason="token"}` and `audit` log lines
(`admin request rejected: missing or invalid token`) show clients that still use a removed token. The operator's
own token lives in `<name>-operator-token`; delete that Secret to make the operator generate a new one.

## Browsers, origins and the UI

To keep web pages that a browser visits from calling an admin port the browser can reach (including through DNS
rebinding), FastMock refuses every admin request with an `Origin` header unless:

- the origin is listed in `FASTMOCK_ADMIN_ALLOWED_ORIGINS` (exact `scheme://host[:port]`), or
- the origin is the admin server itself (`Origin` equals `http(s)://` plus the request's `Host`), which is how
  the built-in UI calls the API.

Refusals answer `403 {"error":"forbidden","details":["origin not allowed"]}` with an access file or OIDC
configured, `403 {"error":"origin not allowed","details":[]}` with static tokens only, and count as
`fastmock_admin_auth_failures_total{reason="origin"}`. Non-browser clients do not send `Origin` and are not
affected.

With `FASTMOCK_AUTH_DISABLED=true` the same-origin exception does not apply, and browser requests (those with a
`Sec-Fetch-Site` header) must also address the admin port by an IP address, `localhost` (or a `*.localhost`
name) or the host of an origin in `FASTMOCK_ADMIN_ALLOWED_ORIGINS`. A page that points its own host name at the
admin port is therefore refused even for reads, which carry no `Origin` header.

The UI is a static application served from the admin port. With token login it authenticates every call with
the bearer token, which it keeps only in the tab's session storage. With [OIDC sign-in](#oidc-sign-in) it uses the
session cookie and sends the `X-FastMock-Request` header on changes. It is delivered
with a strict Content-Security-Policy (`default-src 'none'`, `script-src 'self'`, `frame-ancestors 'none'`, no
inline or third-party scripts) and renders data as text, never as HTML. Publish it only over TLS (see [Helm: Gateway API](helm.md#exposing-the-admin-ui-with-gateway-api)) and set
`FASTMOCK_ADMIN_ALLOWED_ORIGINS` to its public URL.

## TLS and mTLS

- **Data port:** `FASTMOCK_TLS_CERT_FILE` and `FASTMOCK_TLS_KEY_FILE` enable HTTPS with HTTP/2 and HTTP/1.1
  (rustls, TLS 1.2 and 1.3 only). `FASTMOCK_TLS_CLIENT_CA_FILE` enables client certificate verification;
  `FASTMOCK_TLS_CLIENT_AUTH=required` (default) rejects clients without a valid certificate. The SHA-256
  fingerprint of a verified client certificate is passed to stubs as `x-fastmock-client-cert-sha256`; a header
  of that name sent by a client is removed first, so it cannot be forged. TLS handshake failures are counted in
  `fastmock_tls_handshake_failures_total`.
- **Admin port:** plain HTTP; terminate TLS at the Gateway or ingress and keep the port reachable only from
  inside the cluster.
- **PostgreSQL and Valkey:** see [Storage connections](#storage-connections).
- **Outgoing:** callbacks, proxy stubs and recording to `https://` URLs verify the server certificate against
  the public Mozilla root certificates compiled into the binary (`webpki-roots`), plus the certificates in
  `FASTMOCK_OUTBOUND_CA_FILE` when it is set (Helm: `outboundCA.configMap`). Use it for receivers whose
  certificates are issued by your organisation's CA; certificate verification is never switched off.
- **Kafka and Schema Registry:** `FASTMOCK_KAFKA_SECURITY_PROTOCOL` selects TLS, SASL or both (`ssl`,
  `sasl_plaintext`, `sasl_ssl`) for publishing and for contract tests. Broker certificates are verified against
  the same public roots plus `FASTMOCK_KAFKA_TLS_CA_FILE` (also trusted by an `https://` registry); a client
  certificate can be presented for mTLS. SASL supports `PLAIN`, `SCRAM-SHA-256` and `SCRAM-SHA-512`; the
  registry supports HTTP basic authentication. Inconsistent settings stop the server at start-up
  ([Secure connections](../guide/kafka.md#secure-connections)). Broker and registry addresses come only from
  the configuration, never from stubs, so the egress policy below does not apply to them; scope them with the
  egress NetworkPolicy.

## Storage connections

- **PostgreSQL:** set `FASTMOCK_DATABASE_SSL_MODE=verify-full` and, for a private CA,
  `FASTMOCK_DATABASE_SSL_ROOT_CERT`. `prefer` and `require` encrypt but do not check the server certificate, so
  use `verify-full` wherever the network path is not fully trusted. For certificate authentication add
  `FASTMOCK_DATABASE_SSL_CERT` and `FASTMOCK_DATABASE_SSL_KEY` (the certificate's common name is the database
  user, as with PostgreSQL `cert` authentication).
- **Valkey:** use a `rediss://` URL; the server certificate and host name are always verified. Set
  `FASTMOCK_VALKEY_TLS_CA_FILE` for a private CA and `FASTMOCK_VALKEY_TLS_CERT_FILE` with
  `FASTMOCK_VALKEY_TLS_KEY_FILE` when the server requires client certificates.
- **Least privilege:** give FastMock its own database and user. With the default `FASTMOCK_DATABASE_MIGRATE=auto`
  the server user needs `CREATE` on the schema, even when no migration is pending. With `skip` it needs only
  `USAGE` on the schema and `SELECT`, `INSERT`, `UPDATE` and `DELETE` on its tables (including
  `_sqlx_migrations`); the schema owner is used only by the `fastmock migrate` Job
  ([Database](database.md#running-migrations-separately)). In Valkey use an ACL user limited to FastMock's key
  prefix and commands, with `FASTMOCK_VALKEY_USERNAME` and `FASTMOCK_VALKEY_PASSWORD`:

  ```text
  ACL SETUSER fastmock on >CHANGE-ME ~fastmock:* -@all +get +set +psetex +del +incrby +pexpire +mget +unlink +scan +zadd +zrangebyscore +zrem +evalsha +script|load +ping
  ```

  Add `+select` when the URL selects a database other than `0`. The key pattern must match
  `FASTMOCK_VALKEY_PREFIX`. With [mail](../guide/mail.md) enabled, also allow its event channel and the
  publish/subscribe commands: `&fastmock:mail:events:* +publish +psubscribe` (the channel pattern follows the
  prefix too; new Valkey users have no channel access by default).
- Mount CA files, client certificates and keys from Secrets; FastMock reads them once at start-up, so a rotated
  certificate needs a restart.

## Egress policy

Everything FastMock sends on behalf of stubs (callbacks, proxy stubs, recording, contract tests, mail provider
webhooks) goes through HTTP clients with the same rules, and proxied gRPC calls through an HTTP/2 client with the
same rules:

- schemes `http` and `https` only; user names and passwords in URLs are refused;
- redirects are never followed; proxy settings from the environment are ignored;
- `FASTMOCK_CALLBACK_ALLOWED_HOSTS`: when set, only these host names (`hooks.example.com`) or suffixes
  (`*.svc.cluster.local`) are contacted;
- built-in address ranges that are never contacted: loopback, link-local (cloud metadata endpoints), unspecified
  and multicast addresses; IPv4 addresses embedded in IPv6 are checked as IPv4. `FASTMOCK_CALLBACK_DENIED_CIDRS`
  adds ranges; `FASTMOCK_CALLBACK_OPEN_BUILTIN_CIDRS` opens addresses of the built-in ranges. The check runs on every resolved address inside the DNS resolver, so the address that is
  checked is the address that is connected to.
- a callback whose scheme, host or port comes from a template (for example `{{request.json.callbackUrl}}`) may
  reach private, shared, loopback and link-local addresses (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`,
  `100.64.0.0/10`, `127.0.0.0/8`, `169.254.0.0/16`, `fc00::/7`, `fe80::/10`, `::1`, and the same ranges embedded
  in IPv6) only when its host is listed in `FASTMOCK_CALLBACK_ALLOWED_HOSTS`. The check runs on the resolved
  address at connection time, like the denied ranges. Callback URLs written out in the stub are not affected;
- a space of the access file can have an [egress list](access-control.md#egress-lists): calls made for its stubs
  (proxy stubs, callbacks, contract tests, mail provider webhooks) must match it as well as the server-wide rules;
- gRPC upstreams get FastMock's client certificate (`FASTMOCK_GRPC_PROXY_CLIENT_CERT_FILE`) only when their
  `host:port` is in `FASTMOCK_GRPC_PROXY_CLIENT_CERT_HOSTS`, and only through proxy stubs of the global area (which
  need `stubs:write` granted globally) and recordings; stubs of spaces cannot target these upstreams. A proxy stub
  to such an upstream makes it reachable, as FastMock, by every client that reaches the data plane, so list only
  upstreams meant for that and keep the data plane on a test network.
- Proxied calls and callbacks carry the hop counter `x-fastmock-proxy-hops`; a request that already went through 3
  FastMock hops is not forwarded again and schedules no callbacks (they are recorded as failed with
  `callback loop`), and gRPC calls are never proxied to FastMock's own listeners.
- gRPC upstreams receive request data only after they answered with an HTTP/2 SETTINGS frame (and, over TLS,
  negotiated ALPN `h2`). Add the cluster's pod and Service ranges to `FASTMOCK_CALLBACK_DENIED_CIDRS` when stubs
  should not reach in-cluster services at all.
- Unmatched requests and gRPC calls of every space go to the global recording target and become global stubs; a
  recording needs `recordings:write` granted globally.

Recommended: set `FASTMOCK_CALLBACK_ALLOWED_HOSTS` to the services your mocks call back, and add a Kubernetes
egress NetworkPolicy with the same scope ([Helm: NetworkPolicy](helm.md#networkpolicy)). Add internal ranges
such as the cluster's service and pod CIDRs or `10.0.0.0/8` to the denied list when callbacks only go to
external receivers.

## Secrets

- Secrets come from files in `FASTMOCK_SECRETS_DIR` (a mounted Secret) or `FASTMOCK_SECRET_<NAME>` variables.
  Names are validated, so a secret reference cannot read other files.
- Stubs can use a secret only for HMAC signatures of callbacks, only by name, and only if the name is listed in
  `FASTMOCK_STUB_SECRETS`. Templates cannot read secrets at all. The `stubSecrets` list of a space in the access
  file binds secrets to spaces: a secret that some space lists is available only to the spaces that list it and
  to global stubs ([Access control: spaces](access-control.md#spaces)).
- Contract tests can send a secret as a header value only if it is listed in `FASTMOCK_CONTRACT_SECRETS`, only to
  the targets bound to it there (host, and scheme and port when the binding names them), never to FastMock's own listeners, and only in runs started by a principal that
holds `contracts:secrets` globally (the built-in `admin` role bound globally, or a custom role in a global
binding). A name
  cannot be both a stub secret and a contract secret, so HMAC keys never leave the server. Values of contract
  secrets are masked wherever they appear in stored run results and in the journal
  ([Contract testing](../guide/contract-testing.md#secrets-and-redaction)).
- Plugins read their own secrets (for example a provider's signing key); they are not exposed to stubs.
- Database and Valkey passwords can be passed separately (`FASTMOCK_DATABASE_PASSWORD`,
  `FASTMOCK_VALKEY_PASSWORD`) so they never appear in URLs, ConfigMaps or command lines. Kafka SASL and Schema
  Registry passwords (`FASTMOCK_KAFKA_SASL_PASSWORD`, `FASTMOCK_KAFKA_SCHEMA_REGISTRY_PASSWORD`) are separate
  variables as well; take them from a Secret.
- `GET /__admin/info`, API errors and logs do not include secret values or connection URLs.

## Redaction

FastMock masks secrets as `***` in the request and response data it stores for display and shows. One set of rules
applies everywhere:

| Where | What is masked |
|---|---|
| Headers | Names in `FASTMOCK_REDACT_HEADERS` (authorization, cookies, API keys, signatures and more) and every header whose name contains `token`, `secret`, `password`, `key`, `signature`, `sig`, `hmac` or `credential`. `Authorization: Bearer x` becomes `Bearer ***`, keeping the scheme. |
| Query strings | Parameters named in `FASTMOCK_REDACT_JSON_KEYS` (`?access_token=***`), also nested (`user[password]`, `user.password`) and percent-encoded. |
| URLs | User name and password, sensitive parameters of the query and of the fragment; also in header values such as `Location` and `Referer`. |
| JSON bodies | Values of keys in `FASTMOCK_REDACT_JSON_KEYS` at any depth (`password`, `token`, `client_secret`, `otp`, `pin`, `cvv`, ...). Key matching ignores case, `-` and `_`. JSON, forms and URLs inside string values are masked too. |
| Form, multipart and XML bodies | The same keys as form fields (also nested), multipart part names, XML elements and attributes. |
| Logs | Callback URLs are logged without query strings; delivery errors never contain the URL. |

Redaction is applied to the journal, `GET /__admin/callbacks`, the request events, MCP answers, the UI, near-miss
reports, contract-test excerpts, the audit log, logs and trace spans. Matching and templates always work on the
original request. Names decide what is a secret: a secret in a field with an ordinary name is stored and shown as
received, so add the names your services use.

Viewers read stubs (`GET /stubs`, `/stubs/{id}`, `/export`, `/stubs/unused`, `POST /stubs/find-by-metadata`) with
the same rules applied to the stub definition: matchers on sensitive headers, sensitive query and form parameter
names and all cookies show `{"equalTo": "***"}`; basic-auth passwords, sensitive keys in `equalToJson`,
`jsonBody`, callback and message bodies, metadata and text bodies, sensitive callback URL parameters and sensitive
proxy, callback and message headers show `***`; `jsonPath` and `xpath` matchers that name a sensitive key have
their expected value and quoted literals masked; multipart parts with a sensitive name have their content masked.
Editors see stubs unchanged. Contract-test request and response excerpts are shown to editors only. Recording replaces sensitive request
headers, parameters and body fields with "must be present" conditions instead of storing their values. Recorded
responses are kept as the upstream sent them, because the mock has to replay them
([Recording: secrets](../guide/recording.md#secrets)).

Extend the lists for your domain (for example `FASTMOCK_REDACT_JSON_KEYS` with `iban,cardNumber`). Setting
either variable replaces the default list, so include the defaults ([Configuration](configuration.md#request-journal)).

## Template sandbox

Templates are Handlebars with a fixed set of helpers:

- no access to files, environment variables, secrets, the network or the clock beyond `now`;
- no partials, no custom helpers from stubs, no code;
- template source is limited to 256 KiB, rendered output to 8 MiB and intermediate values to 32 MiB per render;
- the parsed request JSON is built once per request and only for bodies up to 200,000 JSON nodes;
- regular expressions in matchers and helpers use a linear-time engine with a compiled-size limit (256 KiB), so
  no input can cause catastrophic backtracking;
- XML is parsed without DTDs or external entities, with node and depth limits.

## Resource limits

| Limit | Default | Setting |
|---|---|---|
| request body | 10 MiB | `FASTMOCK_MAX_BODY_BYTES` |
| data of open requests, calls and sessions | a quarter of the memory limit, half of it per client address | `FASTMOCK_MAX_INFLIGHT_BODY_BYTES` |
| connections of the data port / per client address | by the memory limit, 8,192 / 4,096 with 512 MiB | `FASTMOCK_MAX_CONNECTIONS`, `FASTMOCK_MAX_CONNECTIONS_PER_IP` |
| connections of the admin port / per client address | 1,024 / 256 | `FASTMOCK_ADMIN_MAX_CONNECTIONS`, `FASTMOCK_ADMIN_MAX_CONNECTIONS_PER_IP` |
| request headers | 64 KiB | `FASTMOCK_MAX_HEADER_BYTES` |
| time to send headers | 30 s | `FASTMOCK_HEADER_READ_TIMEOUT` |
| HTTP/2 streams per connection | 200 | `FASTMOCK_HTTP2_MAX_CONCURRENT_STREAMS` |
| gRPC request messages / bytes per call | 10,000 / 64 MiB (each message at most the request body limit, also after gzip) | `FASTMOCK_GRPC_MAX_STREAM_MESSAGES`, `FASTMOCK_GRPC_MAX_STREAM_BYTES` |
| gRPC idle time / call duration | 60 s / 1 hour | `FASTMOCK_GRPC_STREAM_IDLE_TIMEOUT`, `FASTMOCK_GRPC_MAX_STREAM_DURATION` |
| response and chaos delay | 15 min | `FASTMOCK_MAX_DELAY` |
| journal write queue | 2,048 entries, 1/32 of the memory limit | `FASTMOCK_JOURNAL_QUEUE`, `FASTMOCK_JOURNAL_QUEUE_BYTES` |
| journal size | an eighth of the memory limit in memory mode, 4 GiB per space with PostgreSQL | `FASTMOCK_JOURNAL_MAX_BYTES` |
| callbacks kept in memory mode | 100,000 and 48 MiB | fixed |
| scenario states kept in memory mode | 16 MiB, those that expire first go first | fixed |
| matchers per stub | 64 | fixed |
| JSON nodes parsed per request | 200,000 | fixed |
| form parameters / multipart parts / cookies | 10,000 / 64 / 256 | fixed |
| callback delay / attempts | 7 days / 50 | fixed |
| Kafka publications in flight | 256 per replica | fixed |
| proxied response body | 16 MiB | fixed |
| recorded stubs per session | 1,000 | `FASTMOCK_RECORDING_MAX_STUBS` |
| mail message size / recipients | 10 MiB / 100 | `FASTMOCK_MAIL_MAX_MESSAGE_BYTES`, `FASTMOCK_MAIL_MAX_RECIPIENTS` |
| mail connections / per client address | 256 / 32 | `FASTMOCK_MAIL_MAX_CONNECTIONS`, `FASTMOCK_MAIL_MAX_CONNECTIONS_PER_IP` |
| mail session / idle time | 10 min / 30 s | `FASTMOCK_MAIL_SESSION_TIMEOUT`, `FASTMOCK_MAIL_IDLE_TIMEOUT` |

Importers (OpenAPI, AsyncAPI, WireMock, MockServer, Postman, HAR, WSDL, GraphQL schemas, Microcks artifacts) have
their own size, count and depth limits, listed on their pages; a YAML document may expand (with its aliases) to
1,000,000 values and 32 MiB of text, in the operator to 200,000 values and 4 MiB. Panics in request handlers are caught and turned
into `500 {"error":"internal error"}` (`fastmock_panics_total`); errors returned to clients never contain stack
traces, file paths or SQL.

## Mail

The [mail module](../guide/mail.md) is off until `FASTMOCK_MAIL_ENABLED=true`. When it is on:

- **It never relays.** FastMock has no outgoing SMTP, relay or forwarding; every accepted message is stored and
  nothing else. Links in messages are extracted, never followed. Provider webhooks are the only outgoing traffic,
  and they go through the callbacks outbox and the [egress policy](#egress-policy).
- **Listeners.** Mail ports are separate from the HTTP and admin ports (the server refuses to start otherwise).
  Publish them only to the networks that send test mail, with a NetworkPolicy like the data port; in Kubernetes
  the chart and the operator put them on a Service of their own.
- **TLS.** With a certificate (`FASTMOCK_MAIL_TLS_CERT_FILE`, or the data-plane certificate), SMTP offers
  STARTTLS, IMAP STARTTLS and POP3 STLS, and logins are accepted only after TLS unless
  `FASTMOCK_MAIL_ALLOW_PLAINTEXT_AUTH=true`. Keep that switch off wherever credentials matter. After STARTTLS the
  session state is reset, a second STARTTLS is refused, and a connection that sends data behind the STARTTLS
  command is closed. The implicit-TLS listeners (`*_SMTPS_*`, `*_IMAPS_*`, `*_POP3S_*`) need a certificate.
- **Authentication.** SMTP accepts any credentials by default, which suits a test network. Set
  `FASTMOCK_MAIL_SMTP_REQUIRE_AUTH=true` with `FASTMOCK_MAIL_SMTP_USERS` (SHA-256 hashes) or managed tokens
  holding `mail:write` when the SMTP port is reachable from more than the applications under test. IMAP and POP3
  always require a managed token with `mail:read` or a mailbox password; mailbox passwords are stored as salted
  PBKDF2 hashes and are never returned. Failed logins are answered after a delay and close the connection after
  `FASTMOCK_MAIL_MAX_AUTH_FAILURES`.
- **Credentials are never logged or stored.** SMTP passwords, tokens and mailbox passwords do not appear in logs,
  the audit log or the SMTP transcript (AUTH lines are masked, message bodies are replaced by their size). Webhook
  signing keys and URL passwords are write-only in the API.
- **Viewing HTML.** Message HTML is served only by `/__admin/mail/messages/{id}/html` with
  `Content-Security-Policy: sandbox; default-src 'none'; img-src data:; style-src 'unsafe-inline'` and
  `X-Content-Type-Options: nosniff`, and the web UI shows it with the same policy: no scripts, forms, frames or network requests, a unique origin, and no remote
  images unless a viewer asks for them with `images=allow`. Show it only in an `<iframe sandbox>` without
  `allow-scripts` and `allow-same-origin`. Raw messages and attachments are served as downloads with sanitised
  file names and `Content-Security-Policy: sandbox; default-src 'none'`.
- **Access.** Captured mail is scoped by space with `mail:read`, `mail:write` and `mail:delete`
  ([Access control](access-control.md#permissions)); messages of the global area need the permission globally.
  Mail often holds personal data and one-time codes, so keep `FASTMOCK_MAIL_MAX_AGE` short.
- **Limits.** Message size, recipients, line length, connections (global and per client address), session and
  idle time, MIME depth and parts, search, wait and stream concurrency are bounded; see
  [Mail: limits](../guide/mail.md#limits-and-retention) and [Configuration](configuration.md#mail).

## MCP endpoint

`/mcp` on the admin port lets coding agents use FastMock through the Model Context Protocol
([MCP for coding agents](../guide/mcp.md)). It follows the admin API's rules rather than adding its own:

- the same authentication (static and managed tokens, OIDC bearer JWTs, SSO sessions with the CSRF header) and
  the same origin check;
- every tool performs admin API requests with the caller's credentials, so it needs exactly the permission of
  that route, in the same spaces, and returns the same masked data;
- changes are audited like REST changes and marked with `via: mcp`;
- results are bounded in size, and the request body is limited to 8 MiB.

Give agents their own short-lived tokens with the smallest role, bound to spaces where possible, and keep the
endpoint as reachable as the admin API and no more. `FASTMOCK_MCP_ENABLED=false` removes it.

## Audit log

Every change through the admin API is recorded:

- in the store (PostgreSQL table `fm_audit`, kept 90 days), readable by admins with `GET /__admin/audit?limit=100`;
- as a log line with target `audit` (`"message":"admin change"`), including rejected calls
  (`admin request rejected: missing or invalid token`, `... permission missing`), ready to be shipped to your log
  system.

Events carry `principalKind` (`token`, `apiToken`, `user`, `anonymous`) and, for changes inside a space, `space`; `role` lists the role
names of the principal's bindings. Changes made through the [MCP endpoint](../guide/mcp.md) carry `"via": "mcp"` and
the tool name (`mcpTool`) in `detail`.

```json
{"events":[{"id":15,"at":"2026-11-19T05:49:27.026723055Z","principal":"me","role":"admin","principalKind":"token","action":"reset","detail":{"requests":19,"callbacks":7,"scenarios":0}}]}
```

```json
{"level":"WARN","message":"admin request rejected: permission missing","principal":"ci","kind":"token","path":"/__admin/kv/x","permission":"state:write","target":"audit"}
```

`fastmock_admin_changes_total{action}` counts changes per action, `fastmock_admin_auth_failures_total{reason}`
rejected calls (alert `FastMockAdminAuthFailures`).

## Containers and Kubernetes

The image is distroless (no shell, no package manager) and runs as user 65532. The Helm chart and the operator
run pods with:

- `runAsNonRoot`, read-only root file system, no privilege escalation, all capabilities dropped,
  `RuntimeDefault` seccomp;
- no service account token mounted and no service links;
- the admin token file and secrets mounted read-only with mode `0440`;
- separate Services for data and admin ports, so they can be exposed and restricted separately;
- optional NetworkPolicies for ingress, egress and the bundled databases.

The operator creates and updates only objects that do not exist yet or that the `FastMock` controls, passes the
server only the environment keys it rendered, and uses referenced Secrets and ConfigMaps only when they carry
the label `fastmock.franshub.io/allow-mount: "true"` ([Operator: Policies](operator.md#policies)).

FastMock sends no telemetry anywhere unless you configure an OTLP endpoint.

## Supply chain

- Builds are reproducible from `Cargo.lock` (`cargo build --locked`) and base images pinned by digest.
- A release is built only from a commit on `main`, and a published version is never replaced by another commit.
- Dependencies are checked against the RustSec advisory database (`cargo audit`) and kept current.
- In your pipeline, build the image from source, scan it, generate an SBOM, sign it (for example with cosign),
  push it to your registry, and allow only that registry: in Kubernetes with an admission policy, and for the
  operator with `server.allowedImagePrefixes`.
- Pin the image by digest in production values.

### Verifying published images and charts

Every release image (`franshub/fastmock`, `franshub/fastmock-operator`) carries:

- a keyless [cosign](https://docs.sigstore.dev/cosign/) signature from the release workflow, on the multi-arch
  index and on each platform image, stored as an OCI referrer in the Sigstore bundle format (cosign 3 reads it;
  cosign 2 reports `no signatures found`);
- a GitHub build provenance attestation (SLSA v1) on the multi-arch index, signed the same way;
- per platform, the SBOM (SPDX) and the SLSA provenance that BuildKit generated during the build;
- inside the binaries, their dependency list (`cargo auditable`), which image scanners read.

From 0.1.1 the Helm charts in `oci://ghcr.io/frans-hub-io/charts` are signed and attested the same way.

Check the signature and the provenance of an image (replace the version and, for the operator, the image name):

```sh
VERSION=0.1.2
IDENTITY="https://github.com/frans-hub-io/fastmock/.github/workflows/release.yml@refs/tags/v${VERSION}"
ISSUER=https://token.actions.githubusercontent.com

cosign verify --certificate-identity "$IDENTITY" --certificate-oidc-issuer "$ISSUER" \
  docker.io/franshub/fastmock:${VERSION}
cosign verify-attestation --type slsaprovenance1 --certificate-identity "$IDENTITY" \
  --certificate-oidc-issuer "$ISSUER" docker.io/franshub/fastmock:${VERSION} > /dev/null
```

For 0.1.0 the first command prints (followed by the verified claims as JSON):

```text
Verification for index.docker.io/franshub/fastmock:0.1.0 --
The following checks were performed on each of these signatures:
  - The cosign claims were validated
  - Existence of the claims in the transparency log was verified offline
  - The code-signing certificate was verified using trusted certificate authority certificates
```

With the GitHub CLI (signed in), `gh attestation verify oci://docker.io/franshub/fastmock:${VERSION} --repo
frans-hub-io/fastmock` checks the same provenance. A chart is verified like an image, for example
`cosign verify --certificate-identity "$IDENTITY" --certificate-oidc-issuer "$ISSUER"
ghcr.io/frans-hub-io/charts/fastmock:0.4.2`.

Read the BuildKit SBOM and provenance of one platform, and the digest to pin:

```sh
docker buildx imagetools inspect docker.io/franshub/fastmock:${VERSION} \
  --format '{{ json (index .SBOM "linux/amd64").SPDX }}' > fastmock-${VERSION}-amd64.spdx.json
docker buildx imagetools inspect docker.io/franshub/fastmock:${VERSION} \
  --format '{{ json (index .Provenance "linux/amd64").SLSA }}' > fastmock-${VERSION}-amd64.provenance.json
docker buildx imagetools inspect docker.io/franshub/fastmock:${VERSION} --format '{{ .Manifest.Digest }}'
```

## Hardening checklist

- [ ] One token per client, minimal role, stored in a secret manager; rotation documented.
- [ ] People sign in through OIDC with group bindings instead of shared tokens; session TTL and idle timeout
      match your off-boarding needs; `user:` bindings use `sub` (or `oid`); the admin UI on its own host name.
- [ ] On a shared instance every team's space has `pathPrefixes` or `hosts`; with the operator,
      `policy.spaceFromNamespace` is on or RBAC on `mockapis` matches who may write into which space.
- [ ] Managed tokens of people who leave are revoked (the token list shows the creator).
- [ ] Admin port reachable only from tests, Prometheus and the Gateway (NetworkPolicy `adminFrom`).
- [ ] UI only over TLS, `FASTMOCK_ADMIN_ALLOWED_ORIGINS` set to its URL; `/metrics` not published.
- [ ] `FASTMOCK_CALLBACK_ALLOWED_HOSTS` set; egress NetworkPolicy with the same scope.
- [ ] `FASTMOCK_STUB_SECRETS` lists only the keys stubs need; `FASTMOCK_CONTRACT_SECRETS` binds each contract
      secret to the host of its service only.
- [ ] Redaction lists extended for your domain's sensitive fields.
- [ ] Kafka over `sasl_ssl` or `ssl` with a dedicated user that may write only the mocked topics and read only
      the contract topics; `PLAIN` only over TLS.
- [ ] `FASTMOCK_KAFKA_ALLOWED_TOPICS` set when Kafka is shared; `FASTMOCK_KAFKA_CONTRACT_TOPICS` lists only the
      topics contract tests must read (empty disables reading).
- [ ] `FASTMOCK_UI_DATA_PLANE_URL` set to the public data-plane origin when the UI is exposed.
- [ ] Journal and callback retention as short as your tests allow.
- [ ] With mail: mail ports reachable only from the applications under test; a certificate configured and
      `FASTMOCK_MAIL_ALLOW_PLAINTEXT_AUTH` off; `FASTMOCK_MAIL_SMTP_REQUIRE_AUTH=true` on shared networks;
      `FASTMOCK_MAIL_MAX_AGE` as short as your tests allow.
- [ ] PostgreSQL with `FASTMOCK_DATABASE_SSL_MODE=verify-full`, dedicated database and user; the server user
      without DDL rights when migrations run as a separate Job.
- [ ] Valkey over `rediss://` with an ACL user limited to FastMock's prefix and commands.
- [ ] Image from your registry, pinned by digest; operator `server.allowedImagePrefixes` set.
- [ ] Alerts from the chart's PrometheusRule routed to the owning team; audit log shipped.
