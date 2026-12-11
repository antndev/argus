# Argus

Self-hosted monitoring for a handful of servers. Small agents report metrics and check results to a node, the node
builds the dashboard from what it receives and sends alerts to your phone as encrypted web push notifications. A
second node outside your network can watch the first one and take over when it is gone.

## What it does

- Agent as one static binary for Linux (amd64, arm64) and FreeBSD, as a container image and as a Home Assistant
  add-on. It collects CPU, memory, load, filesystems, network per interface, temperatures per sensor, mdraid, NVMe
  SMART, Docker containers, failed systemd units and pending reboots, and runs http, tcp, ping, file age and exec
  checks.
- Node with SQLite storage, alert rules, the dashboard and web push. Two nodes sync every 15 seconds.
- Dashboard in Leptos with uPlot charts, built into the node binary. Added to the home screen of a phone it is also
  the app that receives the notifications. No app store app and no relay service.
- [ZeroByte](https://github.com/nicotsx/zerobyte) integration. Argus reads every backup schedule and its mirrors from
  the ZeroByte API, takes instant events from its webhook and alerts when a backup or mirror fails or is overdue.

## How it fits together

```
agents ──HTTPS──▶ internal node ◀──sync, started by internal──▶ external node ◀──HTTPS── agents
                     │                                     │
                     └──▶ push service (Apple, Google) ◀───┘
                                     │
                                     ▼
                         Argus on your phone's home screen
```

- One internal node is enough. Without an external node leave out `peer` (Settings, External node, Two nodes off).
- Every host belongs to one node, its `site`: `internal` (the default) or `external`. That node evaluates the
  host's rules and sends its alerts.
- Agents at home report to both nodes. After 60 seconds without sync each node takes over the hosts it still
  receives reports from. An alert that was already sent is never sent again.
- The node that raises an alert encrypts it for each phone and hands it to the phone's push service directly. The
  text travels inside the encrypted message, so the phone never has to reach a node to read it.
- Nothing ever connects into the home network: the internal node starts every sync.

## Node

```sh
argus-node serve --config /data/argus.json
argus-node check --config /data/argus.json   # validates the config without starting
argus-node token       # prints a new random token
argus-node reset-password --config /data/argus.json   # removes the dashboard password and TOTP
```

Everything is configured either in the dashboard under Settings or in the JSON file. Changes in the dashboard save
on their own and go to the file, changes to the file apply within a few seconds. If the file does not exist the node
creates it with defaults. Agent tokens may be written in clear text, the node replaces them with
their sha256 on the next load. The dashboard never shows secrets, only whether one is stored.

The dashboard always needs a password, and it is never part of the config file. On the first visit the dashboard asks
for a new one; this only works within 15 minutes after the node starts, so nobody else on the network can claim an
unconfigured node later. The node keeps only the argon2 hash, in its database. Change it under Settings, Security,
where you can also turn on two-factor authentication with TOTP codes from an authenticator app. If the password or
the phone is lost, run `argus-node reset-password` on the server (in Docker:
`docker exec argus-node /argus-node reset-password --config /data/argus.json`), which also turns off TOTP, and set a
new password within 15 minutes. After five wrong attempts the login waits 30 s, longer with every further mistake.
With two nodes the internal node owns the password and hands it to the external node with every sync, together with
the key that signs sessions, so one login works on both. Set, change and reset it on the internal node.

Give both nodes one name, for example `argus.example.com`. Your internal DNS points it to the internal node, public
DNS to the external node, and the external node serves the whole dashboard. The phone app then opens at home and on
the road and talks to whichever node it reaches, with the same login and the same push subscription. If the
dashboard should not be reachable from the internet, use two names instead (`argus.internal.example.com` and
`argus.external.example.com`) and expose only the paths in the Caddy example below on the external one.

`crates/argus-node/node.example.json` shows every option. The important parts:

- `peer`: the other node. The node that sets `url` starts the sync, both use the same `token`.
- `zerobyte`: API access and the webhook token for backup monitoring.
- `shared`: settings both nodes keep identical. The node with the newer `revision` wins, on equal revisions the node
  that starts the sync wins.
  - `agents`: host id to that host's token or its sha256. A value of exactly 64 hex characters counts as a sha256,
    so use `argus-node token` for new tokens.
  - `checks`: http, tcp and ping checks per host id. The node hands them to that agent with the reply to its next
    report. Commands and file checks only exist in the agent's own config.
  - `services`: standalone http, tcp and ping checks that belong to no host, for a device without an agent. A home
    agent runs each one (the first one in `order` that reports, or the one set as `runner`), but the dashboard shows,
    orders and alerts it as its own service.
  - `rules`: metric thresholds. `metric` is `group|item|field` with `*` as wildcard, `hosts` accepts globs and
    `!exclusions`, `for` is how long the condition must hold. `message` is the alert's title in the dashboard and
    on the phone, for example `"Disk {item} on {host} is {value} full"`; it can use `{host}`, `{item}`, `{value}`,
    `{limit}` and `{for}`, and without it the title is the rule name, the item and the host. Host unreachable, checks that fail or degrade three runs
    in a row (a single lost ping is not enough), degraded RAID, SMART
    warnings, failed systemd units, pending reboots and containers that stopped although their restart policy is
    `always` or `unless-stopped` always alert. A container stopped by hand (`docker stop`, `docker compose stop`) shows
    as stopped and does not alert.
  - `push`: the contact address the push services ask for, the key pair (created on the first start), the
    addresses where phones confirm receipt, an optional daily status message and the registered devices. After three
    notifications within two minutes the node holds further changes and sends one summary two minutes later.
  - `backup_max_age`, `retention` (every report, 5-minute, hourly and daily averages) and the host `order`.
  - `connection`: `interval` (default) or `persistent`, see below.

Removing a host from `agents` also removes it from the dashboard. Its history stays until retention removes it.

### Connections

With `interval` every agent sends each report as its own HTTPS request and the internal node syncs every 15 seconds.
With `persistent` every agent keeps one WebSocket open to each node and the internal node keeps one open to the
external node. Agents still report at their `interval`, but the nodes pass on every new report, alert and setting
at once instead of waiting for the next sync. A dropped connection is rebuilt on its own, with pauses that grow up to
32 seconds between attempts; until then reports and syncs go by request as with `interval`, so nothing is lost and
no alert fires just because a connection dropped. A sync that gets no answer over the open connection within 10
seconds counts as dropped, so a connection that died silently, for example when the router gets a new public address,
is replaced long before the node alert. Host and node alerts still need 90 and 60 seconds without any data. Both modes use the same paths (`/api/v1/ingest`, `/api/v1/sync`), so a reverse proxy needs no change as long
as it passes WebSocket upgrades, which Caddy does by default.

Run the node behind a reverse proxy that terminates TLS. With one name for both nodes a plain
`reverse_proxy argus-node:8090` is enough. Example with Caddy for an external node whose dashboard stays private:

```
argus.external.example.com {
	@public path /api/v1/ingest /api/v1/sync /api/v1/push/receipt/*
	handle @public {
		reverse_proxy argus-node:8090
	}
	respond 404
}
```

## Agent

```sh
argus-agent run --config /etc/argus/agent.toml
argus-agent once --config /etc/argus/agent.toml      # print one report as JSON, sends nothing
argus-agent install --config /etc/argus/agent.toml   # set it up as a service, systemd on Linux, rc.d on FreeBSD
```

`crates/argus-agent/agent.example.toml` documents every option. Besides the checks in its own config the agent runs the http, tcp and ping
checks the node hands out for it. Set `checks = false` on a `[[nodes]]` entry to ignore them, for example on the
node that is reachable from the internet.

### Linux in Docker

One container per machine. On a host without a node:

```yaml
services:
  argus-agent:
    image: ghcr.io/antndev/argus-agent:latest
    pid: host
    network_mode: host
    read_only: true
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    restart: unless-stopped
    volumes:
      - /:/host:ro,rslave
      - ./agent.toml:/etc/argus/agent.toml:ro
```

Set `root = "/host"` and `docker = "/var/lib/docker"` in the agent config. The agent reads the containers from
Docker's data directory and their CPU and memory from the cgroups, both through the read-only host mount, so it never
touches the Docker socket. Docker keeps health check results only in memory and never writes them to its data
directory, so Argus shows whether a container runs, not whether it is healthy; watch that with an http check.
`rslave` makes filesystems mounted after the container started (a late RAID, a remount after maintenance) visible to
the agent; Docker Desktop does not support it, drop it there. For NVMe SMART add `devices: ["/dev/nvme0"]` and
`cap_add: [SYS_ADMIN]`.

On a host that runs a node, the node image brings the agent along. Put `agent.toml` next to `argus.json` and the node
starts the agent as its own process:

```yaml
services:
  argus:
    image: ghcr.io/antndev/argus-node:latest
    user: "0:0"
    pid: host
    network_mode: host
    read_only: true
    cap_drop: [ALL]
    cap_add: [SETUID, SETGID]
    security_opt: ["no-new-privileges:true"]
    restart: unless-stopped
    volumes:
      - /:/host:ro,rslave
      - ./argus:/data
```

The agent needs root to read Docker's data directory. The node starts it, then gives up root and runs as user 65534,
so the part that answers on the network never runs as root. `./argus` belongs to 65534 with mode 711 and `agent.toml`
is readable (644): the agent runs as root without capabilities, so it needs the execute bit on the folder to reach its
config. With the host network the
node listens on its `listen` address directly; use `127.0.0.1:8090` when the reverse proxy runs on the same host.

Leave `systemd` off in a container. The collector runs `systemctl` to list failed units, which only works for the
native binary on a Linux host; with a `root` prefix it reports an error instead.

### Linux without Docker

For a host without Docker, such as a small Raspberry Pi, run the static binary as a systemd service. Copy it out of
the agent image on any machine with Docker, `linux/arm64` for a Raspberry Pi and `linux/amd64` for a PC:

```sh
docker create --platform linux/arm64 --name argus-linux ghcr.io/antndev/argus-agent:latest none
docker cp argus-linux:/argus-agent argus-agent-linux-arm64 && docker rm argus-linux
```

Then as root on the host, with `root = ""` and `agent = "native"` in the config:

```sh
install -m 755 argus-agent-linux-arm64 /usr/local/bin/argus-agent
mkdir -p /etc/argus && vi /etc/argus/agent.toml
argus-agent install --config /etc/argus/agent.toml
```

`install` writes `/etc/systemd/system/argus-agent.service`, enables it and starts it. Running natively, the agent can
also ask systemd for failed units: set `systemd = true` under `[collectors]`. To update, replace the binary and run
`systemctl restart argus-agent`. To remove it:

```sh
systemctl disable --now argus-agent
rm /etc/systemd/system/argus-agent.service /usr/local/bin/argus-agent && systemctl daemon-reload
```

### FreeBSD and OPNsense

Every push to `main` publishes the binary in the image `ghcr.io/antndev/argus-agent-freebsd`. Copy it out on any
machine with Docker and move it to the FreeBSD host:

```sh
docker create --name argus-freebsd ghcr.io/antndev/argus-agent-freebsd:latest none
docker cp argus-freebsd:/argus-agent argus-agent-freebsd-amd64 && docker rm argus-freebsd
```

Then as root on the FreeBSD host:

```sh
install -m 755 argus-agent-freebsd-amd64 /usr/local/bin/argus-agent
mkdir -p /usr/local/etc/argus && vi /usr/local/etc/argus/agent.toml
argus-agent install --config /usr/local/etc/argus/agent.toml
sysrc argus_agent_enable=YES && service argus_agent start
```

On OPNsense the interface descriptions come from `/conf/config.xml` automatically. To remove the agent:

```sh
service argus_agent stop && sysrc -x argus_agent_enable
rm /usr/local/etc/rc.d/argus_agent /usr/local/bin/argus-agent
```

### Values from a JSON file

Software that already reads a sensor often writes its readings to a JSON file. The agent can chart those values and
alert on them without any script. Each `[[files]]` entry names the file on the host (the agent adds `root` in a
container), an `item`, an optional `max_age` and the fields to take. A field's `path` uses the same dotted syntax as
the JSON assertions of http checks, numbers inside strings are accepted too.

```toml
[[files]]
path = "/var/lib/sensor/readings.json"
item = "outside"
max_age = "5m"
fields = [
  { path = "AS_TEMP.value", field = "temperature", unit = "°C", label = "Temperature" },
  { path = "AS_HUMIDITY.value", field = "humidity", unit = "%", label = "Humidity" },
  { path = "AS_PRESSURE.value", field = "pressure", unit = "hPa", label = "Pressure" },
]
```

Each field becomes the series `file|<item>|<field>`, here `file|outside|temperature`, with one chart per field on the
host page and usable in rules like any other metric. When the file is older than `max_age` the agent leaves its values
out instead of reporting stale ones, so the charts show a gap.

### Home Assistant

Add this repository in the add-on store (`https://github.com/antndev/argus`) and install "Argus agent". Protection
mode stays on.

## Phone notifications

Argus uses the web push standard. The node encrypts every notification for each registered phone (RFC 8291) and posts
it to that phone's push service, Apple's on an iPhone. The push service only sees encrypted bytes. No account, app
store app or third-party relay is needed.

1. Turn on phone notifications under Settings, Notifications. The node creates its push key pair.
2. On the iPhone (iOS 16.4 or later) open the dashboard in Safari over HTTPS, tap Share, Add to Home Screen, and open
   Argus from the home screen.
3. In Settings, Notifications tap Enable and allow notifications, then send a test notification.

The phone confirms every notification to the addresses in `push.receipt_urls`, so list the dashboard and the node
that is reachable from outside. Settings, Notifications shows which messages were confirmed. With `status_every`
set, the node sends a short all clear at that interval so a broken path shows up within a day. A phone that ends its
subscription is removed automatically and logged.

### Reminders and acknowledging

Every alert sends one push when it fires and one when it resolves. With `shared.push.repeat`, for example
`"repeat": { "critical": "1h" }` (Settings, Notifications), the push repeats while an alert of that severity keeps
firing, at least 5 minutes apart; warnings stay quiet unless `warning` is set too. Reminders that are due together
arrive as one message, only the node that owns the alert sends them, and the time of the last push is stored with the
alert, so a restart neither repeats nor loses one. Acknowledge an alert on the Alerts page to stop its reminders until
it resolves; the acknowledgement reaches the other node with the next sync.

A failing check alerts as critical. Set `severity = "warning"` on a check in the agent config, on a central check or
on a service to make its failures warnings. When you start using `repeat`, a check `severity` or a rule `message` in
the shared settings, update the external node before the internal node, older nodes reject the unknown fields.

## ZeroByte integration

Configured under Settings, ZeroByte or in the `zerobyte` block. Argus only reads and receives, it never
starts or changes a backup.

- API. Set `url` and `api_key`. Every `interval` (default 5 minutes) the node asks the API for every schedule, its last
  run and its mirrors. Schedules deleted in ZeroByte disappear from Argus with the next request.
- Webhook. Every backup run arrives within seconds, with its size. The overview charts the size of every schedule
  over the last 30 days. Add a notification destination of type Generic
  Webhook in ZeroByte with method POST, JSON enabled and the keys `title` and `message`, URL
  `https://<node>/api/v1/hooks/zerobyte/<webhook_token>`. Enable start, success, warning and failure on every backup
  schedule and add the node's origin to ZeroByte's `WEBHOOK_ALLOWED_ORIGINS`. The token in the URL authenticates
  ZeroByte, the dashboard creates one when the integration is turned on.
- Argus alerts when a backup or mirror fails or when no success arrived within `shared.backup_max_age` (default 25 h).

## Images

Every push to `main` runs the tests and publishes `ghcr.io/antndev/argus-node` (amd64), `ghcr.io/antndev/argus-agent`
(amd64, arm64, its static binary also runs without Docker) and `ghcr.io/antndev/argus-agent-freebsd`, each tagged `latest`, with the version from `Cargo.toml`
and with the commit. The Home Assistant add-on pulls the version tag.

## Development

```sh
cargo test --workspace --exclude argus-ui
rustup target add wasm32-unknown-unknown && cargo install trunk --locked
trunk serve            # dashboard on :8080, proxies /api to a node on :8090
```

## License

[PolyForm Noncommercial 1.0.0](LICENSE). Commercial use requires a separate license. Third-party notices are in
[NOTICE.md](NOTICE.md), the threat model in [SECURITY.md](SECURITY.md).
