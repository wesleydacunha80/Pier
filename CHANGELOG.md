# Changelog

All notable changes to Pier are listed here, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
versions follow [Semantic Versioning](https://semver.org/).

Binaries for every version are on the [Releases](https://github.com/joveptesg/Pier/releases) page.
Update a running panel from **Settings → Updates**.

## [Unreleased]

## [1.9.107] - 2026-12-28

### Added
- **Settings → Image updates**: one token by which CI jobs tell Pier that an image
  has a new version. Pier pulls it and redeploys the services that use it, and
  the job sees a failure. The notice goes to `/.well-known/pier/image` on any
  domain Pier serves, so the panel port can stay closed.
- **Vaultwarden** in the catalog: a password manager for the Bitwarden apps, with
  its data in a named volume. It can be created on a remote server.
- The dashboard and each server's page show the server's network traffic over
  the last 30 days: in, out and total, with a bar per day. Every server is
  counted: the one Pier runs on, those with an agent, and other Pier panels
  (which count for themselves). Counting starts with this version and covers the
  interface of the default route only, so container traffic is not counted
  twice. The daily totals are kept for 13 months and survive restarts of Pier,
  of an agent and of the server. A Pier in a container on a Docker network, as
  with the bundled `docker-compose.yml`, cannot see the server's interface and
  says so. API: `GET /api/v1/system/traffic` and
  `GET /api/v1/servers/{id}/traffic`.
- Your own apps can run on another server, x86_64 or ARM, while Pier's server
  only manages them: docker-compose files, Dockerfiles and Git repositories
  (Dockerfile, Railpack or docker-compose with `build:`). Choose the server when
  creating the service. Pier clones the repository and sends the source; the
  chosen server builds it for its own processor. Git keys never leave Pier.
  Registry logins and the `.env` go along. Only global admins can put an app
  there, change its repository or, when it has a docker-compose file, its
  variables; project editors can redeploy it.
- Deleting a service on a server that does not answer now fails and keeps the
  service, instead of forgetting containers that go on running. The dialog then
  offers to delete it from Pier only.
- Deleting a database removes its backups only after the database is gone.
- A server that still has services can no longer be removed from Pier: they
  would have counted as services of Pier's own server.
- The service page lists the containers of a service on another server and shows
  their logs.
- Databases on another server can be backed up and restored, by hand and on
  schedule, to the same storages as before, and their databases, users and
  passwords are managed from the Databases tab.
- An existing service can be moved, with the data in its volumes, from Pier's own
  server to one with an agent, or back: *Danger zone → Move to another server*,
  for global admins. Pier first lists what is in the way and changes nothing.
  Then it gets the images ready while the service runs, stops it, copies each
  volume and compares every file with the original, starts the copy and checks
  that it runs. Only then does the service belong to the new server. If anything
  fails, or the move is cancelled, the same containers start again where they
  were.
  - The data on the old server is never removed by the move. The page shows it,
    and removes it when asked to, after the service's name is typed.
  - For another processor, public images are pulled for it, and an app with one
    Dockerfile or Railpack build is built again from the commit that runs.
  - Not moved: clusters, scaled services, services with a public port, with
    folders of the server (bind mounts), with shared or external volumes, or
    with data in unnamed volumes. Nor to a server that has another version of
    its image under the same name, or from one agent straight to another.
  - While data of a move is left on a server, no other service can take its
    name, and the service is only deleted from Pier when that is asked for.
  - Owners, permissions, links and file capabilities are kept. POSIX ACLs and
    other extended attributes are not: Docker does not copy them.
- **Auto-healing works on the other servers too**, with the settings and limits
  of Pier's own server:
  - A service that crashed there is brought back, with the same attempts and
    alerts. A server that does not answer is not taken for a crash.
  - Each server's own disk is watched and Docker's leftovers are removed when it
    passes the limit, never volumes. *Settings → Cleanup* and *Settings →
    Auto-healing* clean a chosen server by hand. The daily scheduled cleanup
    stays on Pier's own server.
  - *Sleep when idle*, stopped or frozen, can be turned on for a service there.
    The agent on that server answers the visit and wakes the service, even while
    Pier is down or cannot be reached from there. While the agent itself restarts,
    a few seconds, a visit to a sleeping service gets an error. Only visits by
    its domain wake it, not those to the server's address and port.
- Not yet on another server: scaling your own apps, public ports,
  the data browser, rolling back a docker-compose app, renaming, and
  choosing the network.
- **Agents have to be updated for these**, as the panel's *Update* button covers
  only the server it runs on: see
  [Updating the agents](INSTALL.md#updating-the-agents). An older agent works as
  before, without the traffic and what is listed above for other servers.
- **Agents are updated from the panel.** Settings → Updates lists the other
  servers, tells whether the agent of each is the one this panel has, and
  updates one or all of them. The
  file goes there from the panel, over the connection it already has. The agent
  restarts in a few seconds and containers keep running; when the new one does
  not come up, the old one is put back. While a deploy, a move or a task runs
  there, the update is refused.
- **Quick Install** (optional) puts the agent on a server from the Servers page.
  A global admin enters the address, SSH port, user and private key, compares the
  server's fingerprint, and Pier connects over SSH and runs the same script as
  the install command, showing its output. The key is used in memory for that
  install only and is not saved. The user has to be root or have sudo without a
  password. The install goes on when the page is closed; its start and outcome
  are in the audit log (`server.quick_install`). The command to copy and run by
  hand works as before. See [Adding a server](INSTALL.md#adding-a-server).
- Pier on ARM can manage x86_64 servers too. The install command used to hand
  every server the agent of Pier's own architecture, which could not start on
  the other one. A Pier installed with the one-liner has the x86_64 agent from
  its next update on. The other way round needs a Pier built from source, with
  `pier-agent-linux-arm64` and `pier-net-helper-linux-arm64` from the release
  put in `/opt/pier/bin`.

### Changed
- Pages left open notice that Pier was updated and load themselves again. One
  that is in use, or holds text not sent yet, waits until that is done.
- A server's page keeps its list of containers and its status up to date.
- Settings → Updates shows how far an update of Pier or of an agent is, in
  percent, as told by the server. Reloading the page or opening it elsewhere
  shows the update that is running, and *Update* cannot be pressed again.
- The card of an agent server on the Servers page has the layout of the local
  one: live CPU, memory and disk bars, hostname and uptime. The last heartbeat
  reads as time elapsed, with the full local date on hover.
- Releases carry no new amd64 build of Pier itself for now, arm64 only
  (`pier-agent` and `pier-net-helper` come for both). On an x86_64 server the
  *Update* button reinstalls the last amd64 build; update from source there.
- Pier uses less of the server it runs on:
  - **Network.** Pages, scripts, styles and API answers are sent gzip-compressed
    (about a fifth of the bytes). htmx, which no page used, is no longer shipped,
    and uPlot is loaded on the architecture page only. A tab in the background
    stops its periodic polling until it is looked at again (a deploy or update
    page that is following one keeps following it). The deploy badge is told by
    the server when a deploy starts or ends, and otherwise looks once a minute
    (`GET /api/v1/events/deploys`, a WebSocket; `/sse` after it for proxies
    that stop WebSocket), and the dashboard reads
    Docker's counts again when a container starts or stops, and every 30 s
    besides. Both fall back to polling when the socket cannot be opened.
  - **CPU and memory.** Reading host metrics no longer walks the process table
    twice per request, alert rules and the CPU sampler no longer load it at
    all, and the sampler runs every 2 s. Static files are served without a copy
    per request. The systemd unit and the Docker image cap glibc's memory
    arenas (`MALLOC_ARENA_MAX=2`).
  - **Disk.** A running build writes its log to the database every 1.5 s at
    most, where it rewrote the whole log every three lines, and the SQLite write-ahead log
    is cut back to 4 MB after a checkpoint. Build logs, task and schedule
    output older than 90 days are emptied once a day (the deployments and runs
    stay listed), and alert events of that age are deleted; the SQL runner's
    history, an audit trail, is kept. The setting `history.retention_days`
    changes the age and `0` keeps everything. A newly created Traefik container keeps at most 30 MB of
    Docker log where the daemon logs to json-file (its default); one that
    already exists is not recreated for it.
- The panel has a current-page marker in the sidebar, one keyboard focus ring,
  and a little depth on cards and primary buttons. All of it lives in the cached
  stylesheet, and each page is about 7 KB smaller before compression.
- The dashboard's 24-hour charts have a scale fitted to the data, values on the
  vertical axis, clock times under the grid, a dashed line at the average and a
  point on the curve under the pointer. Still plain SVG, no chart library.
- Styles and scripts carry a stamp of their contents in their address, so an
  update is seen without clearing the browser cache.

### Fixed
- Deleting a service with its volumes also removes what its containers wrote as
  root in a folder beside the compose file (`./data:/data`). On the server Pier
  runs on, that folder stayed behind with its data, only a log line said so, and
  a new service with the same name used it again. When a folder still cannot be
  removed, the panel says so and where it is; its deploy key is removed in any
  case. Without *delete volumes* the files of root are left alone, as before.
- The page of a server connected by an agent lists its containers. The panel
  asked for all of them, the agent only answered for one service, and the page
  said there were none while the log filled with "error decoding response body".
  The agent on each server has to be updated for this
  ([Updating the agents](INSTALL.md#updating-the-agents)); until then the page
  says so.
- The agent installs on a server when Pier's own server is behind NAT, as on
  Oracle Cloud and AWS. The certificate of such a panel does not name its public
  address, and the install script stopped with "no alternative certificate
  subject name matches". It now checks the same certificate by the name
  `localhost`, which it always has. Nothing has to be changed on Pier's server.
- Stop, Start, Restart and Redeploy act on the server where the service runs, and
  on each of them when its replicas or cluster nodes are on several. So does
  "Save & Redeploy", except for clusters. They used the Docker of the main server
  only: Stop left a remote service running, and Restart started a second, empty
  copy on the main server. Volumes are kept. Restart and Redeploy first check
  that every server answers: when one does not, the error names it and nothing is
  stopped. The redeploy of every service after a change to the mesh reaches the
  other servers too. *Force deploy* pulls the image again only with an updated
  agent.
- Renaming a service, changing its network, switching its public port, resizing
  its cluster and "Save & Redeploy" of a cluster are refused for one on another
  server, where they changed the main one instead. Saving the variables of such a
  cluster without redeploying still works.
- Auto-healing no longer takes a service whose replicas or nodes are all on other
  servers for a missing one.
- A server promoted to its own panel no longer leaves its services behind as
  services of Pier's own server, where a later backup, restore or deletion could
  reach another service of the same name. The server stays listed as *Detached*
  with its services: Pier no longer deploys, changes or backs them up, and
  removing the server deletes what this panel has of them. Containers, volumes
  and backup files are not touched. If the promotion fails, *Manage from here
  again* on the server's page undoes it
  (`POST /api/v1/servers/{id}/reattach`); a server that was in the mesh has to
  be added to it again.
- The promotion is refused, before the agent is asked, when the server is to be
  detached and one of its services also runs on another server.

## [1.9.106] - 2026-12-22

### Added
- **Fast wake** for services that sleep when idle, off by default (service page,
  Advanced, or `auto_sleep_fast` in `PUT /resources/{id}/settings`). The idle
  container is frozen where it would be stopped: it keeps its memory, uses no
  CPU and runs again in milliseconds. The request that wakes it is held and
  answered by the app itself, with no waiting page. Not for apps that keep
  connections open (WebSocket, SSE): those stay frozen until another visit.
- **Sleep now** and **Wake now** on the page of a service that sleeps when idle
  (`POST /resources/{id}/sleep` and `/wake`), to try its wake without waiting
  for the idle time.

### Changed
- A sleeping service that is started is asked for an answer every 50 ms at
  first, where it was every 500 ms, so its visitors wait less.

## [1.9.105] - 2026-12-22

### Added
- MCP server (`mcp/`) to operate Pier from Claude and other AI clients. It uses
  the person's own API token, so their global and project roles apply.
- The dashboard shows host facts, gauges and 24-hour charts of CPU, memory and
  disk. The history is kept in memory and starts over when Pier restarts.

### Fixed
- The containers and images pages follow the light theme.
- On narrow screens the sidebar can be closed and wide tables scroll sideways.
- Icon-only buttons have labels and switches show keyboard focus.
- Auto-healing: containers stopped by hand stay stopped, a service that cannot
  be woken is no longer retried forever, one certificate that fails does not stop
  the retries of the others, and scheduled tasks keep a service from sleeping.
- Auto-healing texts are translated in all eight languages.

## [1.9.104] - 2026-12-22

### Added
- **Auto-healing** (**Settings → Auto-healing**). On by default:
  - Services stuck in a restart loop, never started or without their container
    are brought back: up to 5 attempts, then one alert. Containers stopped by
    hand are left alone. Restarting containers whose health check fails is
    optional.
  - The disk is cleaned when it is 85 % full, at most every 6 hours.
  - Traefik is restarted at night to retry certificates with less than 14 days
    left, up to 3 times.
- **Sleep when idle**, off by default, for each service (service page, Advanced,
  or `auto_sleep_minutes` in `PUT /resources/{id}/settings`). The container
  stops after the chosen time without traffic and the next visit starts it,
  showing a waiting page meanwhile. Only for services with one container, a
  domain and no public port; not for databases.
- The built-in alerts "container down" and "container restarts" are now sent;
  nothing triggered them before.

### Fixed
- A domain shown as "expiring" or "expired" stayed that way after its
  certificate was renewed, and the expiry of most certificates was not read.
- Starting or restarting a service with an image from a private registry sends
  the registry credentials of its project.

## [1.9.103] - 2026-12-22

### Added
- **Certificates through a DNS record** (ACME DNS-01), in Settings → Proxy. The
  server no longer has to be reachable from the internet, so sites on a local
  network can have HTTPS too. Any DNS provider of
  [lego](https://go-acme.github.io/lego/dns/) works; its credentials are stored
  encrypted and passed to the Traefik container as environment variables. HTTP
  on port 80 stays the default. Remote servers use it only when that is turned
  on, and then keep a copy of the credentials.
- **HTTP and HTTPS ports of the proxy** can be changed on the server the panel
  runs on. Redirects and links in the panel follow the HTTPS port. Links to
  sites on remote servers get that port too, although those stay on 443.
- When Traefik does not start with new proxy settings, the previous ones come
  back and the reason is shown on the page.

### Changed
- Changing the proxy settings while the proxy is turned off no longer starts it.

### Fixed
- Deleting a service removes every container it has: all replicas, including
  those on other servers, the temporary one of a redeploy without downtime and
  leftovers of a failed deploy. When one cannot be removed the service is kept
  and the panel says which, instead of leaving it running unseen.
- A service can no longer be deleted in the middle of a deploy, which could
  bring its containers back.
- Backups chosen for deletion are only deleted once the containers are gone.

## [1.9.102] - 2026-12-22

### Added
- Alerts and test messages (email, Telegram, Discord, Slack) are sent in the
  language chosen in **Settings → Notifications**; they were always in English.
  Until one is chosen they are sent in Brazilian Portuguese.

### Changed
- Names and severities of the built-in alerts, progress of Pier, Docker and
  system updates, and the remaining API errors are translated in the panel
  (updates and API errors: Portuguese, English elsewhere).
- The service catalog (descriptions and form fields) is translated to
  Portuguese; other languages still show it in English.
- Alerts show the comparison as `>` or `<` instead of `gt` or `lt`.

## [1.9.101] - 2026-12-22

### Fixed
- Redeploying a service that was scaled and went back to one container no longer
  logs a port registration error (`UNIQUE constraint failed`). The port it
  already holds is recognised as its own.

## [1.9.100] - 2026-12-22

Fork release on top of 1.9.0. Fork versions count from .100, above every 1.9.x
and below 1.10.0 of the original project.

### Added
- Binaries for ARM (`linux-arm64`); the installer and panel updates pick the
  right one for the server.
- **Redeploy without downtime**, off by default, for Docker Image services
  (service page, Advanced, or `zero_downtime` in `PUT /resources/{id}/settings`).
  Redeploy pulls the image again, starts it in a temporary container beside the
  running one and moves traffic once it answers; the service then gets its own
  container back on the new image. If the new version does not start, the
  running one stays. A service scaled to several replicas is replaced one
  replica at a time. Services with volumes are redeployed as before.
- The installer and updates turn on Docker's `live-restore`, so containers keep
  running while Docker itself restarts. Other settings in
  `/etc/docker/daemon.json` are kept, and Docker is reloaded, not restarted.
  `PIER_SKIP_LIVE_RESTORE=1` turns this off.

### Changed
- An update from the panel is refused while a service is being deployed, and
  the installer waits up to 10 minutes for running deployments before it stops
  Pier. `PIER_IGNORE_DEPLOYS=1` skips the wait.
- Certificates of removed domains are cleaned up when Traefik is recreated or
  restarted from the panel, no longer at every start of Pier.

### Fixed
- Restarting or updating Pier no longer recreates a Traefik that already runs
  with the right configuration, which took every site offline for a moment.
- A proxy turned off in the settings stays off when Pier restarts.
- Redeploying, restarting or changing the env of a scaled catalog service keeps
  its replicas. It used to come back as a single container while Traefik still
  routed to the replicas, so its domains answered 502 until it was scaled again.
- Scaling a Docker Image service routes to the port set for it, not always to 80.
- The "Docker is older than 29.10" banner goes away as soon as Docker has been
  updated from the panel; it used to stay until the page was reloaded.

## [1.9.0] - 2026-12-22

### Added
- The panel warns when Docker is older than 29.10: a banner on every page for
  the server the panel runs on, and a note on the server page for each remote
  server. Pier still works with older Docker, but a future update will require
  Docker 29.10 or newer.
- **Settings → Updates** now shows Traefik, Docker and system packages next to
  Pier, for the server the panel runs on, and updates each with a button:
  - Docker is updated from its own package repository. All containers restart,
    so the panel says so and asks first; those that ran before are started
    again, those that were stopped stay stopped.
  - System packages (Ubuntu and Debian) can be installed all at once or
    security updates only. The list shows what changes; containers are not
    restarted, and the page says when the server needs a reboot.
  - Docker packages held with `apt-mark hold` are left alone, and
    `/etc/pier/self-update.disabled` turns all of these buttons off.
  - An update cut off by a reboot is shown as such, and the same button
    finishes it.

  Servers get the service behind the Docker and system buttons with their next
  Pier update.
- Administrators see the number of waiting updates in the header, next to the
  version. It counts Pier, Traefik, Docker, and the system when it has security
  updates or needs a reboot.

### Changed
- HTTPS requests the panel makes (update checks, Git providers, notifications,
  the npm registry proxy) now trust the server's system certificate store
  instead of a list built into Pier. A certificate authority added to that
  store, such as a company CA, is now trusted. The installer sets up the
  `ca-certificates` package this needs.
- Bundled libraries moved to new major versions, among them the Docker client,
  the template engine, the HTTP client and the two-factor (TOTP) library.
- Updating Pier also updates BuildKit and railpack, which until now stayed at
  the version of the first install. The build cache and the memory limit are
  kept. `PIER_SKIP_RAILPACK=1` is now remembered for later updates;
  `PIER_SKIP_RAILPACK=0` turns it back on.
- "Auto-check for updates" now works: Pier checks every six hours. Turned off,
  there is no background check and no number in the header.
- The panel keeps running when Docker is stopped or fails to start. If Pier
  starts before Docker, it sets up Traefik and container networks as soon as
  Docker answers; until now that took a restart of Pier.

### Removed
- The "Update Mode" setting (automatic, notify, manual). It was saved but never
  had any effect; updates are installed only when you press the button.

### Fixed
- The container list on a server's page shows container names again; the
  Name column had been empty since 1.3.0.

## [1.8.2] - 2026-12-22

### Changed
- Fresh installs, and the proxy Pier sets up on new remote servers, use
  Traefik v3.8.3. A running proxy is updated from the panel as before.
- Catalog versions refreshed: Elasticsearch and Kibana 9.6.0 (replaces 9.5.7),
  ClickHouse 26.12 (replaces 26.11), Centrifugo v6.10.6, Qdrant 1.20.4,
  Audiobookshelf 2.39.0, Terraria vanilla 1.4.6.2, Supabase Postgres
  17.12.0.010. PostGIS can now be created on PostgreSQL 19 (`19-3.7`).
- The pgvector versions of PostgreSQL (`18-pgvector`, `19-pgvector`) now use
  pgvector 1.0.0. An existing pgvector database moves to it the next time its
  service is recreated; then run `ALTER EXTENSION vector UPDATE;` in each
  database that uses the extension. pgvector 1.0 turns on iterative index scans
  for HNSW by default, which can change the speed of queries that filter by
  distance.
- Bundled dependencies updated; the BuildKit builder used by Auto-build is
  v0.35.2 on new installs.

### Fixed
- The live log stream on a service's Logs tab no longer shows every new line
  twice after the stream was paused and resumed or another stack service was
  picked. Refreshing used to hide it only until the next line arrived.
- An env export to S3 storage no longer fails on a single dropped connection
  to the storage: the upload is retried, as database backups already were.

### Security
- Catalog versions with security fixes: Matrix Synapse v1.167.1, Portainer
  2.45.6, Gotify 3.2, Grafana 13.4.0, Gitea 28.5. Updating existing services of
  these kinds to the new version is recommended.

## [1.8.1] - 2026-12-20

### Fixed
- The domain of a RabbitMQ service now opens its management UI. It used to
  route to the AMQP port, so the domain answered with an error. RabbitMQ
  services created earlier get the right route when Pier starts after the
  update; nothing has to be done by hand.
- The Ports list on a service page shows the domain next to the port the domain
  actually routes to, instead of always next to the first port.

## [1.8.0] - 2026-12-19

### Security
- Hardened how file paths and names from service settings are handled: the
  compose file, Dockerfile and root directory of a git service must stay
  inside the cloned repository, and a new service name may not contain `/`, `\`,
  control characters or start with a dot. Existing services keep their
  names. Repository addresses and commit ids from webhooks are now always
  passed to git as values, never as options. Updating is recommended.
- A webhook push whose signature matches no service is now turned away
  before Pier contacts the repository, so forged pushes no longer cause
  git fetches.

### Changed
- Image downloads in deploy logs read like wget: a few lines per image with
  the percentage, a progress bar, the size and the speed, then how long the
  pull took, instead of a line for every layer every moment. Pier downloads
  a stack's images itself before starting it; an image it cannot download is
  left to Docker Compose, as before, so a deploy never fails because of this.
- Deploy logs and the action history are shown in a dark terminal-style
  block with line numbers and colours: sizes, times and numbers in orange,
  progress, paths, quoted names and success words in green, links
  underlined, stage headers in blue, errors in red and warnings in yellow.
  Colours a tool printed itself are kept, and "Copy log" still copies plain
  text.

### Fixed
- Scaling now works for services deployed from git that build from a
  Dockerfile or with Railpack. "Apply" on the Scaling tab used to fail with
  "Catalog has no docker section". The replicas run on the main server,
  where the image is built. A git push, redeploy or restart keeps all of them
  instead of going back to one container.
- Services deployed from git with their own docker-compose file can be
  scaled too. The replicas copy the compose service the domain routes to,
  even when the file sets a `container_name` or a fixed host port; the image
  is built once and Traefik balances the domain across all copies. Other
  services of the stack keep one container. Changing the number of replicas
  starts or stops only the copies added or removed, so the running
  containers keep serving. The service needs a domain before it is scaled.
- Redeploying a service that runs as several replicas, by a git push or the
  Redeploy button, no longer takes its domain down. The new image is built
  first, then the replicas are replaced one at a time: each leaves the
  Traefik route, is recreated, and comes back once it accepts connections
  on its port, while the others keep serving. Before, every replica was
  recreated at once and the domain answered 502 for several seconds. Pier
  waits for a new replica as long as its container keeps running, up to 30
  minutes, so a slow start (Rails, a JVM, migrations at start) is fine. If
  the new version stops, restarts or never answers, the deploy is marked
  failed with the container's last output, and the replicas already replaced
  are returned to the previous version one at a time, so the whole service
  keeps running the previous version with all its replicas. A service with
  one container is redeployed as before.
- Pier rewrites a service's Traefik route file in one step. Traefik could read
  the file while it was half written, drop the service's domains and answer
  404 for a couple of seconds, which could happen whenever a route changed,
  for example on a deploy or a domain edit.
- A scaled service keeps its load-balanced route when it is redeployed or
  its domains are edited. Before, the route was rewritten to point at a
  single container, and requests failed until scaling was applied again.
- The Scaling tab of a service that was never scaled showed its running
  container as "0/1 running".
- Services created from "Public Repository" or "Private Repository (Deploy
  Key)" with a Dockerfile now have their repository, branch and build method
  filled in on the Git tab. Before, only the first deploy used the
  repository: a push deployed nothing, a redeploy rebuilt the first copy of
  the code, and scaling was refused until the Git tab was filled in by hand.
  Services created this way earlier still need the Git tab filled in once.
- A service from "Private Repository (Deploy Key)" built with
  docker-compose failed every deploy after the first with "Host key
  verification failed": the first deploy deleted its key. The key is now
  kept beside the stack's directory instead of inside it, which also keeps it
  out of the image build context. Keys of existing services move there on
  their next deploy.
- Cloning over SSH with a deploy key no longer writes "Could not stat
  .ssh: Permission denied" and "Failed to add the host to the list of known
  hosts" to the deploy log.
- Monorepo services with a root directory: "docker-compose.yml in git" and
  "Re-read ports from git" now read the compose file from the service's own
  directory, as the deploy does. They used to fail with an internal error, or
  read the file of the same name at the repository root.
- The Logs tab of a service shows the log right away instead of "No output
  yet" until the stream was started; while the log is loading it says so.
  Opening the Logs or Domains tab of a git service no longer clones its
  repository: the list of services comes from the deployed compose file.
- The Details card on a service's Overview wraps a long image name or
  project ID instead of running past the card's right edge.

## [1.7.8] - 2026-12-15

### Fixed
- Promoting a server to a standalone panel now carries the services' secrets
  over: environment variables, registry passwords and notification settings
  were unreadable on the new panel, and a redeploy started apps without their
  environment.
- Importing a promotion bundle no longer stops with a database error: the
  promoted server's services land on the new panel's own server, and data
  that belongs to projects left on the old panel is skipped.

### Security
- The promotion bundle is encrypted with a transfer password you set in the
  promote dialog. The new panel asks for it on `/setup`, and only someone who
  knows it can create the first admin there.

### Changed
- The manual promotion bundle download is a `POST` that takes the transfer
  password; a bundle file is imported when the password is entered on `/setup`
  of the new panel (or at once with `PIER_TRANSFER_PASSWORD` set).

## [1.7.7] - 2026-12-15

### Added
- **Backups → Pier** tab for the instance owner: the daily archives of Pier
  itself, a **Create now** button and a download that always asks for the
  account password, since an archive holds the key that decrypts every secret
  in the panel. Only the owner sees the tab and can use its API.
- `pier restore <archive>` puts such an archive in place on a new or rebuilt
  server: database, `.env`, panel certificate and Let's Encrypt certificates.
  It checks the whole archive first, refuses to run while Pier is running and
  keeps every file it replaces. See "Restoring Pier" in INSTALL.md.

### Changed
- The service log (`journalctl -u pier`) now records every request that ends
  in a server error, with its route, status and time taken. To log every
  request, set `PIER_LOG_LEVEL=info,pier::request_log=debug`. Secrets in
  URLs, such as invitation links, are never written to the log.
- Background jobs (alerts, scheduled backups, certificate and DNS checks,
  session cleanup and others) restart on their own if one crashes, and the
  crash is logged with the job's name. Before, a crashed job stayed stopped
  until Pier was restarted.
- `/api/v1/health` now reports `"status": "degraded"` when Docker does not
  answer, the database is unusable, or a background job keeps crashing, and
  lists such jobs in `failing_tasks`. It still answers HTTP 200.
- The daily copy of Pier's own state is now one archive,
  `backups/system/pier-YYYYMMDD-HHMMSS.tar.gz`, and besides the database and
  `.env` it holds the panel's TLS certificate, which agents on other servers
  are tied to, and the Let's Encrypt certificates. The last 7 archives are
  kept. Copies in the old format are removed once 7 archives exist.

### Fixed
- A schedule whose run crashed was skipped as "still running" on every later
  run until Pier was restarted.
- When creating an app from a Git repository, a Dockerfile, Railpack or a
  Docker Compose file, the form offered a target server, but the app was always
  built and run on the main server whatever was picked. The form now says so
  instead of offering the choice. Apps of these types already created are not
  affected.
- The daily copy of Pier's own database and `.env` (kept in
  `backups/system/` under the data directory) was skipped on a day Pier was
  restarted, so a server updated more than once a day never got one. Pier now
  checks every hour and takes a copy when the newest one is a day old.

### Security
- Daily copies of Pier's database, and the one-time copy taken before
  encryption was turned on, could be read by any user on the server. They are
  now readable by the Pier service only, including copies made before this
  update. Updating is recommended.

## [1.7.6] - 2026-12-15

### Added
- The panel is now available in German. Pick "Deutsch" in the language
  switcher; browsers set to German get it by default. The translation is
  machine-made, so corrections from native speakers are welcome.

### Fixed
- `pier --version` started a second copy of the server instead of printing
  the version. `pier`, `pier-agent` and `pier-net-helper` now answer
  `--version` and `--help` and refuse unknown arguments without starting;
  before, a stray `pier-net-helper --version` run as root could take over the
  running helper's socket.

## [1.7.5] - 2026-12-15

### Added
- Updates from the panel can be turned off on a server you manage by hand,
  such as a source build or a fork, so the official release is never
  installed over it. Install with `PIER_DISABLE_SELF_UPDATE=1`, or create
  `/etc/pier/self-update.disabled`; checking for new versions keeps working.
  Suggested in #19.
- The panel is now available in Russian, Brazilian Portuguese, Japanese and
  French. Pick the language from the switcher in the header or on the login
  page; the browser language is used by default. These translations are
  machine-made, so corrections from native speakers are welcome.

### Fixed
- The Spanish and Chinese panels no longer show some recent screens in
  English: database user privileges, deployment history, the init-process
  option and the update-helper warnings are now translated.
- Choosing a language on the login page could make signing in fail in
  Chrome, which kept returning to the login page, and the language picked in
  the switcher was sometimes ignored. Both came from browsers sending cookies
  as separate headers over HTTP/2.
- Starting, stopping or restarting a container showed a garbled message
  ("Container stoped"); each action now has its own message in every language.
- The hint about inline comments in environment variables was cut off
  halfway, and counts of domains, user databases and replicas got an English
  "s" appended in the Chinese panel.
- Counts in the panel now use each language's plural forms ("1 container",
  "3 контейнера", "5 контейнеров") and relative times ("5 min ago") are
  written in the panel language.
- Status words appeared in English in translated panels: in messages, such
  as a schedule run that "succeeded", and on service, container, server,
  backup and task badges ("running", "completed", "database"). They are now
  translated. The page also tells the browser its language, so spell-check
  and screen readers use the right one.
- The Security page logged script errors in the browser console before the
  two-factor status had loaded.
- A service removed from a stack's compose file kept running after the next
  deploy, holding its image on disk. Deploys now remove such leftover
  containers (volumes are kept). Stacks whose compose file sets its own
  top-level `name:` are left as before, since that name can be shared with
  another stack.
- **Clean all** in Settings → Cleanup skipped the *Unused images* row, which
  is usually where most of the space is (images of deleted services), and then
  reported "Nothing to clean". It now removes those images too, using the same
  rules as the row's own button: anything a container, service or rollback
  still needs is kept.

## [1.7.4] - 2026-12-14

### Security
- The MySQL driver of the database browser (`sqlx` 0.9) now uses `rsa` 0.10,
  closing the last open dependency advisory.

### Fixed
- A cleanup command that was killed (for example while the panel restarts)
  showed "Cleanup failed" with no reason; it now says how the command ended.

## [1.7.3] - 2026-12-14

### Security
- Updated third-party dependencies to close all open advisories against Pier's
  lockfile, including fixes in `zip`, `lettre`, `rustls`, `rustls-webpki`,
  `aws-lc-sys`, `quinn-proto`, `ammonia`, `tar`, `cookie`, `bcrypt` and `zstd`.
  Update recommended.
- The bundled SQLite is updated (`rusqlite` 0.44) to pick up an upstream SQLite
  security fix.
- `jsonwebtoken` moved to 10.x. Pier only signs tokens with it (GitHub App), so
  the advisory against 9.x did not apply, but the old line is no longer patched.

### Changed
- GitHub release notes are now taken from this changelog.

## [1.7.2] - 2026-12-14

### Added
- Catalog: Centrifugo, a real-time messaging server (WebSocket, SSE, HTTP API),
  with generated API and token keys and an admin UI.
- Catalog: Bugsink can use a linked PostgreSQL database picked in the deploy form.

### Fixed
- The projects list threw a JavaScript error for languages whose text contains an
  apostrophe, which also broke the redirect after deleting a service.

## [1.7.1] - 2026-12-05

### Fixed
- AmneziaWG healthcheck.
- Protocol and pgvector switches no longer appear for services on remote servers.

## [1.7.0] - 2026-12-05

### Added
- Catalog refresh, wg-easy with AmneziaWG, a protocol choice (TCP/UDP) for ports,
  and pgvector for PostgreSQL.
- S3: virtual-hosted-style addressing, multipart uploads for exports, and a
  warning before large backups.

### Changed
- Redeploys run detached from the browser request.
- SHA-256 commit ids are accepted as real git SHAs.

### Fixed
- Streamed uploads failed on Ceph-based S3 stores.
- Build-cache prune now actually reclaims disk space.
- The installer resumes and retries interrupted downloads.

## [1.6.0] - 2026-11-17

### Added
- System → Backups page, several backup schedules per database, and scheduled
  env exports.
- Catalog: Berth audiobook server.

### Fixed
- Enrolling a node no longer fails with 401 in the install script.
- An unreachable GitHub API no longer aborts the install at the Railpack step.
- Berth always deploys the latest image.

## [1.5.3] - 2026-10-16

### Added
- Settings → Export tab, per-project export, and a Danger Zone block.

## [1.5.2] - 2026-10-16

### Added
- Emergency export of env variables and databases as an encrypted zip.

### Changed
- Fresh installs use Traefik v3.7.14.

### Fixed
- Running git apps were reported as missing.

## [1.5.1] - 2026-10-08

### Fixed
- Databases get real passwords and role privileges, and report honest statuses.
- The same public port could be bound twice on one container.

## [1.5.0] - 2026-10-05

### Changed
- Catalog service versions refreshed; fresh installs use Traefik v3.7.13.

### Fixed
- Bitnami-based clusters, and MongoDB on newer kernels.

## [1.4.3] - 2026-10-03

### Added
- Root self-updater: updating from the panel also refreshes the helper and
  systemd units. Older nodes need a one-time migration, see the install docs.

### Fixed
- A panel action could leave Traefik stopped.

## [1.4.2] - 2026-09-28

### Added
- Containers can run with an init process as PID 1, with a per-service toggle.

### Changed
- Panel pages no longer issue every API call twice.

### Fixed
- The installer installs Docker via get.docker.com, so Debian works, and ships
  `lib-swap.sh` with `curl | bash` installs.
- Logs load on arrival and the stream no longer dies silently.
- Published ports could be silently unpublished on multi-service stacks.
- An inline empty network map in compose produced a duplicate key.

## [1.4.1] - 2026-09-14

### Security
- Hardened secret comparison and agent and webhook authentication. Update
  recommended.

### Added
- Collapsible sidebar groups.

### Fixed
- Deploys stream their log, survive the browser leaving, and stuck deploys settle.
- Generated stacks join `pier-net` and are no longer published to the world.
- Port allocation checks the host first and never gives a compose stack a port
  it did not ask for.
- Image cleanup protects every image a compose stack declares.
- The Clean buttons show what they will delete.
- Errors say why an action failed instead of "Internal error".
- Snapshot backups, the ACME contact email, real IPv4 detection and honest
  healthchecks.

## [1.4.0] - 2026-08-27

### Added
- Catalog: Kasm browser and desktop workspaces.

## [1.3.7] - 2026-08-22

### Fixed
- A port published to the world is never reported as private.

## [1.3.6] - 2026-08-21

### Added
- Canvas: scalable architecture layout with collapsible groups.
- A versioned GitHub release is published whenever the version changes.

### Fixed
- Postgres data was lost when its container was recreated.
- Env and compose updates now sync the on-disk state with the database.
- Compose stacks get Pier labels, real CPU usage and their ports in metrics.
- Update errors show their actual text, and the panel explains why the helper is
  unavailable.

## [1.3.0] - 2026-06-26

First versioned release.

[Unreleased]: https://github.com/joveptesg/Pier/compare/v1.9.0...HEAD
[1.9.0]: https://github.com/joveptesg/Pier/compare/v1.8.2...v1.9.0
[1.8.2]: https://github.com/joveptesg/Pier/compare/v1.8.1...v1.8.2
[1.8.1]: https://github.com/joveptesg/Pier/compare/v1.8.0...v1.8.1
[1.8.0]: https://github.com/joveptesg/Pier/compare/v1.7.8...v1.8.0
[1.7.8]: https://github.com/joveptesg/Pier/compare/v1.7.7...v1.7.8
[1.7.7]: https://github.com/joveptesg/Pier/compare/v1.7.6...v1.7.7
[1.7.6]: https://github.com/joveptesg/Pier/compare/v1.7.5...v1.7.6
[1.7.5]: https://github.com/joveptesg/Pier/compare/v1.7.4...v1.7.5
[1.7.4]: https://github.com/joveptesg/Pier/compare/v1.7.3...v1.7.4
[1.7.3]: https://github.com/joveptesg/Pier/compare/v1.7.2...v1.7.3
[1.7.2]: https://github.com/joveptesg/Pier/compare/v1.7.1...v1.7.2
[1.7.1]: https://github.com/joveptesg/Pier/compare/v1.7.0...v1.7.1
[1.7.0]: https://github.com/joveptesg/Pier/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/joveptesg/Pier/compare/v1.5.3...v1.6.0
[1.5.3]: https://github.com/joveptesg/Pier/compare/v1.5.2...v1.5.3
[1.5.2]: https://github.com/joveptesg/Pier/compare/v1.5.1...v1.5.2
[1.5.1]: https://github.com/joveptesg/Pier/compare/v1.5.0...v1.5.1
[1.5.0]: https://github.com/joveptesg/Pier/compare/v1.4.3...v1.5.0
[1.4.3]: https://github.com/joveptesg/Pier/compare/v1.4.2...v1.4.3
[1.4.2]: https://github.com/joveptesg/Pier/compare/v1.4.1...v1.4.2
[1.4.1]: https://github.com/joveptesg/Pier/compare/v1.4.0...v1.4.1
[1.4.0]: https://github.com/joveptesg/Pier/compare/v1.3.7...v1.4.0
[1.3.7]: https://github.com/joveptesg/Pier/compare/v1.3.6...v1.3.7
[1.3.6]: https://github.com/joveptesg/Pier/compare/v1.3.0...v1.3.6
[1.3.0]: https://github.com/joveptesg/Pier/releases/tag/v1.3.0
