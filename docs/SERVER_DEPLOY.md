# Deploying the rustiphy server

## 1. What it is

`rustiphy serve` hosts multi-repository workspaces for several organizations. It clones the repositories with `git`, indexes them, re-syncs them on push webhooks, and serves the MCP tools over authenticated HTTP (Streamable HTTP, stateless). Admin pages are at `/admin`. The local CLI and the stdio MCP server do not use it and are unchanged.

What is not finished:

- Billing: `polar` works but has not yet received a real event from Polar. `mock` is for tests. `paddle` and `lemonsqueezy` are skeletons that answer 501.
- SSO has been tested against a local mock identity provider only, not a real one.
- One process on one node. There is no clustering or failover.
- No TLS. A reverse proxy is required for any access from another machine.

## 2. Install with Docker

```sh
cp .env.example .env
chmod 600 .env
openssl rand -hex 32   # value of RUSTIPHY_MASTER_KEY
openssl rand -hex 32   # value of RUSTIPHY_ADMIN_TOKEN
docker compose up -d --build
curl 127.0.0.1:7850/healthz
docker compose ps
docker logs --tail 50 "$(docker compose ps -q rustiphy)"
```

Both secrets are required and need at least 32 characters. Every secret `NAME` can also be read from the file named by `NAME_FILE` (Docker secrets), which wins over `NAME`.

The container runs as the non-root user uid 10001, with a read-only filesystem, no capabilities and a tmpfs on `/tmp`. All data is in the volume mounted on `/data`. Settings come from `deploy/server.toml`, mounted read-only: restart the container after editing it. Set `CARGO_BUILD_JOBS` in `.env` to limit the load of the build on a busy machine.

## 3. Run without Docker

`git` must be in `PATH`. Export `RUSTIPHY_MASTER_KEY` and `RUSTIPHY_ADMIN_TOKEN`, then:

```sh
rustiphy serve --config deploy/server.toml --data-dir /var/lib/rustiphy --host 127.0.0.1 --port 7850
```

Without options the server listens on `127.0.0.1:7850` and stores its data in `./rustiphy-data`.

## 4. Reverse proxy and TLS

- Keep the port on `127.0.0.1` (the compose default).
- Set `public_url` to the `https` URL. Webhook and SSO callback URLs are built from it.
- Set `trust_proxy = true` only behind a proxy that sets `X-Forwarded-For`. Its last entry is the client address; `CF-Connecting-IP` is read when that header is missing. When `X-Forwarded-For` is there but its last entry is not an IP address, the address of the connection counts. Without `trust_proxy`, every client behind the proxy shares one address and its rate limits. With it and no proxy, anyone can forge the address.
- Leave `secure_cookies = true`.

nginx example (replace `api.rustiphy.xyz`, the address of the hosted service, by yours):

```nginx
server {
    listen 443 ssl;
    server_name api.rustiphy.xyz;
    ssl_certificate     /etc/ssl/api.rustiphy.xyz.pem;
    ssl_certificate_key /etc/ssl/api.rustiphy.xyz.key;

    client_max_body_size 5m;       # largest webhook body accepted
    client_header_timeout 10s;

    location / {
        proxy_pass http://127.0.0.1:7850;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}
```

Cloudflare Tunnel: add a public hostname to the tunnel, with the service `http://127.0.0.1:7850` when `cloudflared` runs on the host or with `network_mode: host`. In a bridge network, `127.0.0.1` is the `cloudflared` container itself: attach it to the network of the server and use `http://rustiphy:7850`. Then set `public_url` to the `https` address, `https://api.rustiphy.xyz` for the hosted service, and `trust_proxy = true`.

To open the admin pages of a server without TLS from another machine, use an SSH tunnel and browse to `http://localhost:7850/admin`:

```sh
ssh -L 7850:127.0.0.1:7850 host
```

Chrome and Firefox accept `Secure` cookies on `http://localhost`. For a browser that does not, set `secure_cookies = false` for the time of the session.

## 5. First organization

1. Sign in at `/admin` with the operator token (`RUSTIPHY_ADMIN_TOKEN`).
2. Create an organization (name, owner email, plan).
3. Add a workspace.
4. Add a repository (name, remote, branch, `main` by default). A first sync starts if the plan includes syncs.
5. Create an API key.

Names are 1 to 64 lowercase letters, digits, `-` and `_`, starting with a letter or digit. Remotes must use `https`, point to a host of `allowed_git_hosts` (`github.com` and `gitlab.com` by default) and hold no credentials.

For private repositories, declare a credential in `deploy/server.toml` and put the token in `.env`:

```toml
[[git_credential]]
org = "acme"                      # one organization only
host = "github.com"
token_env = "ACME_GITHUB_TOKEN"
# username = "x-access-token"     # default
```

Use a fine-grained, read-only token. A credential is used for its organization and host only.

Members of an organization have a role: `readonly` sees its state, `developer` also starts syncs, `admin` also manages everything but owners, `owner` manages everything in it. Only the operator changes a plan or suspends an organization.

## 6. API keys

- Format: `rsk_<id>_<secret>`. Only a salted SHA-256 hash is stored, so the key is shown once.
- Permissions: `read` (MCP queries and sync states), `sync` (start syncs), `admin` (sign in to the admin pages with the rights of an admin). None implies another.
- Scope: all workspaces, one workspace, or some repositories of one workspace. Repositories out of scope are absent from the graph the key queries. An `admin` key cannot be scoped.
- Expiry: optional, in days.
- Rotate: replaces the key with one of the same rights and expiry. The old one stops at once.
- Revoke: effective on the next request.
- Admin keys: only an owner or the operator creates or rotates a key with the `admin` permission. A key is not tied to a member: removing or demoting someone does not revoke the keys they have seen, so revoke or rotate those. That includes admin keys an admin member created before this rule.

Client setup with Claude Code:

```sh
claude mcp add --transport http rustiphy https://api.rustiphy.xyz/mcp --header "Authorization: Bearer rsk_..."
```

## 7. Endpoints

| Endpoint | Method | Authorization |
| --- | --- | --- |
| `/healthz` | GET | none |
| `/readyz` | GET | none; 503 when the store does not answer or the server is stopping |
| `/mcp` | POST | key with `read`; the key must see exactly one workspace |
| `/mcp/{workspace}` | POST | key with `read` |
| `/api/status` | GET | key with `read` |
| `/api/sync/{workspace}/{repo}` | POST | key with `sync` |
| `/webhooks/github?id=` | POST | `X-Hub-Signature-256` |
| `/webhooks/gitlab?id=` | POST | `X-Gitlab-Token` |
| `/webhooks/billing/{provider}` | POST | provider signature |
| `/api/billing/checkout` | POST | key with `admin`, or an owner or operator session of `/admin`; creates a Polar checkout for one organization, see section 11 |
| `/billing/success`, `/billing/cancel` | GET | none; static pages buyers come back to, they change nothing |
| `/admin` and below | GET, POST | session cookie from the operator token, an `admin` key or SSO; forms carry a CSRF token; `/admin/` redirects to `/admin` |
| `/auth/oidc/login` | GET | none; 404 without SSO |
| `/auth/oidc/callback` | GET | state cookie and authorization code |

### Is the graph fresh?

`/api/status` gives, for each repository, a `sync` object: `status` (`never` until a first sync, then `queued`, `running`, `ok` or `failed`), `commit` (what the index describes), `at` (Unix time), `detail` (the error, if any) and `runs`. After a failed sync, queries keep using the last good commit; `/admin` shows the error and that commit.

Two gaps: a webhook refused for a bad signature is only in the logs and on the delivery page of GitHub or GitLab, and an MCP answer does not tell the agent that the last sync failed. Compare `commit` with the head of the branch to be sure.

Keys are sent as `Authorization: Bearer rsk_...`. An organization on `free` (edition `cloud`) or suspended is refused on `/mcp`, `/api/status` and `/api/sync`.

API errors are JSON: `{"error":{"code":"...","message":"..."}}`. `quota_exceeded` also carries `resource`, `used`, `limit` and `plan`. Admin pages show errors as HTML.

| Code | Status |
| --- | --- |
| `unauthorized` | 401 |
| `forbidden`, `quota_exceeded`, `plan_required`, `suspended` | 403 |
| `not_found` | 404 |
| `already_exists`, `conflict` | 409 |
| `invalid` | 422 |
| `rate_limited` (with `Retry-After`) | 429 |
| `internal` | 500 |
| `not_implemented` | 501 |

A workspace with no synced repository answers `conflict`.

Default limits, all settable in `server.toml`: 300 requests per minute per address, 120 per key, 256 KiB per MCP request and per answer, 5 MiB per webhook body.

## 8. Webhooks

On the organization page, add a webhook for `github` or `gitlab`. The page shows the payload URL and the secret; copy the secret then. It is derived from the master key and is not stored.

- GitHub: repository settings, Webhooks, Add webhook. Payload URL as shown, content type `application/json`, the secret, `push` event only.
- GitLab: project settings, Webhooks. URL as shown, the secret in "Secret token", "Push events" only.

A push syncs the declared repositories whose remote and branch match. Other events and branch deletions are ignored. Accepted requests answer 202 with the queued repositories.

One sync runs per repository at a time. Pushes that arrive while it waits are part of that sync; pushes during a run cause one more run. The server waits `sync_debounce_ms` (2 s) before starting and runs `parallel_syncs` (2) syncs at once. Syncs interrupted by a restart are queued again at start.

Each sync is bounded, with these settings of `server.toml`:

- `git_timeout_secs` (600): longest a single git command may run.
- `git_clone_depth` (1): commits of history downloaded. The index only needs the last one; later syncs stay incremental.
- `max_repo_mb` (1024): largest folder of one repository, with its history, files and index. It is checked while git runs, every half second, so a fast download can pass it briefly.

A sync that passes a limit fails with the reason on the organization page. A failed first clone is deleted. A failed update deletes what it downloaded and keeps the previous version in service. When old history is what fills the folder, it is deleted and the sync tried once more.

## 9. Plans and quotas

| | free | pro | team |
| --- | --- | --- | --- |
| EUR per month | 0 | 10 | 25 |
| Members | 1 | 10 | 100 |
| Repositories | 1 | 10 | 30 |
| Workspaces | 1 | 10 | 30 |
| Active API keys | 0 | 10 | 30 |
| Webhook integrations | 0 | 10 | 30 |
| Hosted queries and syncs | no | yes | yes |

- A `free` organization can declare a repository but cannot query or sync it on the server. The local CLI stays free.
- After a downgrade, data is kept. New items over the limit and syncs are blocked until the organization is within the plan. Queries keep working on a paid plan.
- Suspension keeps the data and stops queries and syncs.
- `edition = "self-hosted-unlimited"` in `server.toml` removes every limit, for a private server. The default is `cloud`.

## 10. Single sign-on (OIDC)

```toml
[oidc]
issuer = "https://accounts.example.com"
client_id = "rustiphy"
client_secret_env = "RUSTIPHY_OIDC_SECRET"

[[oidc.domain]]
domain = "acme.com"
org = "acme"
role = "developer"
```

Declare `{public_url}/auth/oidc/callback` at the provider. The flow is authorization code with PKCE. The provider must send an email address with `email_verified` set to true. Its domain selects the organization. A first sign-in creates the member with the given role and takes a seat; it fails when no seat is left. A sign-in must come back within 10 minutes. One address holds at most 20 pending sign-ins; past that, or past 1000 in all, the oldest is dropped.

Members can sign in only through SSO. Without SSO, give an administrator an `admin` API key.

## 11. Billing

### Polar

```toml
[billing]
provider = "polar"
mode = "sandbox"                                 # or "production"
webhook_secret_env = "POLAR_WEBHOOK_SECRET"
```

In `.env`: `POLAR_WEBHOOK_SECRET` (the `whsec_...` value), `POLAR_PRODUCT_ID_PRO`, `POLAR_PRODUCT_ID_TEAM`. All three are required, and `NAME_FILE` works for each. The server does not start when one is missing.

`POLAR_ACCESS_TOKEN` is optional: an organization access token of Polar with the scope `checkouts:write`. Without it the server starts and reads webhooks, but `POST /api/billing/checkout` answers 503.

`mode` selects the API that creates checkouts: `https://sandbox-api.polar.sh` or `https://api.polar.sh`. The sandbox and production have separate secrets, tokens and product ids: change all of them together.

At Polar:

1. Create the two monthly products.
2. Add a webhook endpoint: URL `{public_url}/webhooks/billing/polar`, format Raw, all the `subscription.*` events. Copy its secret.
3. Tie each purchase to an organization with the metadata `org_id`, set to the organization name used at `/admin`, on the checkout session or on the checkout link. Polar copies it to the subscription. Without it, the metadata `org_name` then the customer `external_id` are used. `reference_id` is ignored on purpose: a buyer can edit it in the address of a checkout link and name another organization. The organization must exist before the purchase.

#### Checkout links without code

A checkout link made in the Polar dashboard is enough for a pilot. Set its success URL to:

`https://api.rustiphy.xyz/billing/success?checkout_id={CHECKOUT_ID}`

Polar replaces `{CHECKOUT_ID}`. The page only thanks the buyer and shows the reference: the plan changes when the signed webhook arrives, never when the page is opened. `/billing/cancel` can serve as return URL.

- Private link for one pilot customer: set the metadata `org_id` of the link to the name of their organization. The plan is then activated automatically. Do not publish this link: every purchase made with it applies to that organization.
- Public link: leave the metadata empty. An `org_id` there would give every purchase to the same organization. The server cannot tell who paid, so it answers 422, changes nothing and logs the subscription id. Activate the plan by hand at `/admin`.

Refused events count towards the 10 failures in a row after which Polar disables the endpoint, and one purchase sends several events. A public link can therefore cut the events of pilot customers too: keep public links to a few supervised sales, and check the state of the endpoint at Polar after each one.

To sell to many customers without supervision, use the checkout endpoint below.

#### Checkout endpoint

`POST /api/billing/checkout` creates one Polar checkout session for one organization. The server sets the metadata `org_id` and the success URL `{public_url}/billing/success?checkout_id={CHECKOUT_ID}` itself.

```sh
curl https://api.rustiphy.xyz/api/billing/checkout \
  -H "Authorization: Bearer rsk_..." -H "Content-Type: application/json" \
  -d '{"org_id":"acme","plan":"pro"}'
```

The answer is `{"checkout_id":"...","url":"https://..."}`: send the buyer to `url`. `plan` is `pro` or `team`.

The caller is either an API key with the `admin` permission, for its own organization, or a session of `/admin` opened by an owner of the organization or by the operator. A session also sends the `csrf` value of the forms of `/admin` in the JSON body. A free or suspended organization can use the endpoint. The admin pages have no button for it yet.

| Status | Meaning |
| --- | --- |
| 200 | checkout created |
| 400 | invalid body or plan |
| 401 | no valid key or session |
| 403 | missing right, or another organization |
| 404 | unknown organization, for the operator only |
| 500 | Polar refused or did not answer: the cause is in the logs |
| 503 | billing, token or product not configured |

#### Subscription events

| Subscription state | Effect |
| --- | --- |
| `active`, `trialing` | plan of the product, suspension lifted |
| `past_due`, `paused`, `trial_ended` | suspended, plan kept |
| `canceled`, `unpaid`, or any `subscription.revoked` event | `free`, suspension lifted |
| `incomplete`, `incomplete_expired` | ignored, nothing was paid |

A planned cancellation keeps the status `active`: access lasts until `subscription.revoked`. No state deletes data. The end of a subscription that another one has replaced is ignored.

Signatures follow Standard Webhooks (`webhook-id`, `webhook-timestamp`, `webhook-signature`), with 5 minutes of tolerance. Polar signs with the decoded secret when it was generated since 2026-09-08, and with the text of the secret when it is older or was chosen by hand: both are accepted. Each `webhook-id` that reaches an organization is stored in `server.redb` and applied once.

| Status | Meaning |
| --- | --- |
| 200 | `outcome` is `applied`, `duplicate`, `stale`, `superseded` or `ignored` |
| 401 | bad signature or timestamp |
| 404 | unknown organization |
| 422 | unknown product or status, or no organization named |

Polar retries every answer other than 2xx, 10 times, and disables an endpoint after 10 failed events in a row. Do not send the events of unrelated products to this endpoint. Refused events are logged as `billing` lines with an `error`.

To check at the first sandbox delivery: the signature is accepted, `metadata.org_id` is present on the subscription, and the statuses sent when payment retries run out.

### Mock

```toml
[billing]
provider = "mock"
webhook_secret_env = "RUSTIPHY_BILLING_SECRET"   # 32 characters or more
```

The `mock` provider is for tests and demonstrations. `POST /webhooks/billing/mock` with the header `X-Mock-Signature`, the hexadecimal HMAC-SHA256 of the raw body, and:

```json
{"id":"evt_1","org":"acme","at":1767225600,"status":"active","plan":"pro"}
```

`status` is `active` (needs `plan`), `payment_failed` (suspends) or `canceled` (moves to `free`). `at` is a Unix time in seconds. The answer gives an `outcome`: `applied`, `duplicate` (same `id` delivered again) or `stale` (older than the last applied event, ignored).

```sh
body='{"id":"evt_1","org":"acme","at":1767225600,"status":"active","plan":"pro"}'
sig=$(printf %s "$body" | openssl dgst -sha256 -hmac "$RUSTIPHY_BILLING_SECRET" | awk '{print $NF}')
curl -H "X-Mock-Signature: $sig" -d "$body" http://127.0.0.1:7850/webhooks/billing/mock
```

## 12. Backup and restore

Only `/data/server.redb` (accounts, keys, plans, audit log) and the two secrets cannot be rebuilt. Clones and indexes under `/data/orgs` come back with a sync. Back up `.env` separately, in a safe place.

Changing `RUSTIPHY_MASTER_KEY` changes every webhook secret: each webhook must then be updated at GitHub or GitLab.

Compose prefixes the volume with the project name, by default the folder name. Check it with `docker volume ls`; the commands below assume `rustiphy_rustiphy-data`. Stop the container before copying the file.

Backup:

```sh
docker compose stop
docker run --rm -v rustiphy_rustiphy-data:/data:ro -v "$PWD":/backup debian:bookworm-slim \
  install -m 600 /data/server.redb /backup/server.redb
docker compose start
```

The copy belongs to root and only root can read it.

Restore:

```sh
docker compose stop
docker run --rm -v rustiphy_rustiphy-data:/data -v "$PWD":/backup debian:bookworm-slim \
  install -o 10001 -g 10001 -m 600 /backup/server.redb /data/server.redb
docker compose start
```

If `/data/orgs` was lost, sync every repository again after the restore. Until then the admin pages still show the last sync state.

## 13. Security notes and limits

- `git` runs without a shell, with hooks, submodules, symbolic links and HTTP redirects off, only against allowed hosts, and without the secrets of the server in its environment.
- Logs are JSON lines on stderr. They hold no token, secret, query string or source code.
- After 10 failed authentications per minute from one address, further failures answer 429. A valid credential is still accepted.
- Admin sessions last 12 hours and are kept in memory: a restart signs everyone out.

Known limits:

- `max_repo_mb` applies to each repository, not to an organization or to the whole server. Watch the disk.
- A source read during the few seconds of a checkout can show shifted lines.
- "Tokens saved" is an estimate.

## 14. Pilot checklist

Manual:

- [ ] TLS and proxy: `https://host/healthz` answers, port 7850 is not reachable from outside, the logs show real client addresses.
- [ ] Real webhook: a push on GitHub or GitLab syncs the repository and the new code is found.
- [ ] Keys: create one, query with it, revoke it, and check that the next request answers 401.
- [ ] Polar sandbox: subscribe, change product, cancel, and check the plan at `/admin` after each. Redeliver one event and check that the answer says `duplicate`. Use a 100% discount code to test without paying.
- [ ] Quota: exceed a limit of the plan and check the `quota_exceeded` error.
- [ ] Isolation: with two organizations, a key of one sees nothing of the other.
- [ ] Backup and restore on a test copy.
- [ ] Local single repository: `rustiphy build` and `rustiphy mcp` work without the server.

Automated:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```
