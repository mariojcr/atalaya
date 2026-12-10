# Collector

`atalaya-collector <config.yaml>` runs once per host. It sends to ClickHouse, to
VictoriaMetrics and VictoriaLogs, or to both. The ClickHouse password
comes from the `CLICKHOUSE_PASSWORD` environment variable (unset means empty),
never from the file. The log level follows `RUST_LOG` (default
`warn,atalaya_collector=info`).

## Configuration

```yaml
node: host-1                   # required: the host name (`instance` in PromQL)
state_dir: /state              # required: log positions and the disk queue

clickhouse:                    # ClickHouse, Victoria or both: at least one
  url: http://clickhouse:8123/ # required
  user: collector              # required: INSERT and SELECT on atalaya.* (docs/deployment.md#clickhouse)
  database: atalaya            # default atalaya
  flush_interval: 30s          # how often rows are sent (default 30s)
  max_spool_mb: 1024           # disk queue limit; the oldest batches go first (default 1024)
  metrics: true                # send metrics here (default true)
  logs: true                   # send logs here (default true); e.g. metrics: false with
                               # victoria.metrics_url keeps only the logs table in ClickHouse

victoria:                      # VictoriaMetrics and VictoriaLogs (see "Sending to Victoria")
  metrics_url: http://victoriametrics:8428   # points, to /api/v1/import
  logs_url: http://victorialogs:9428         # log lines, to /insert/jsonline
  user: writer                 # optional: basic auth (-httpAuth) for both, with the password in
                               # VICTORIA_PASSWORD; never in the URLs, which are refused with credentials
  flush_interval: 15s          # used only without clickhouse (default 15s)
  max_spool_mb: 1024           # disk queue limit, split between metrics and logs (default 1024)

nomad:                         # optional: service discovery and allocation logs
  addr: http://10.0.0.5:4646   # https://… when the cluster uses TLS
  node_id: 9b1c…               # this client's node ID
  ca_file: /etc/nomad.d/tls/ca.pem   # optional: the cluster's CA (also trusted by the scrapes)
  token_file: /secrets/nomad-token   # optional: ACL token with read-job; read once at start
  scrape_tokens: /secrets/scrape     # optional: bearer tokens for services tagged metrics_token=<name>

scrape:
  enabled: true                # default true; false: no Nomad discovery and no static targets, for
                               # when another agent (vmagent, Prometheus) scrapes the node. Logs, host
                               # metrics and the collector's own metrics carry on
  interval: 15s                # default 15s
  static_targets:              # endpoints that are not discovered through Nomad
    - { service: node-exporter, url: http://localhost:9100/metrics }
    # optional token_file: a bearer token, read on every scrape
    - { service: app, url: http://localhost:8080/metrics, token_file: /run/secrets/app-metrics }

logs:
  enabled: true                # default true
  alloc_dir: /var/lib/nomad/alloc          # Nomad allocation logs (only with `nomad`)
  docker_dir: /var/lib/docker/containers   # Docker json-file logs (optional)
  skip_jobs: [victoria-metrics]            # Nomad jobs whose logs are never read (optional); any
                                           # `authKey=` value in the lines that are read is redacted

host:
  enabled: true                # default true: hardware metrics from sysfs
  root: /host                  # where the host's / is mounted; <root>/sys is read (default /host)
  smart:
    enabled: true              # default true
    interval: 1h               # default 1h
    smartctl: smartctl         # binary (it ships in the image)
  chrony:
    enabled: true              # default true: time sync from chronyd
    address: 127.0.0.1:323     # chronyd's command port (default)

syslog:                        # optional: receive syslog
  listen: 0.0.0.0:5514         # UDP and TCP on the same address (default)
  service: syslog              # service of the received lines (default syslog)

rules: {}                      # metric rules, see below
```

Durations take `s`, `m` or `h` (a bare number is seconds) and must be greater
than zero. An unknown key is an error, so a misspelt setting does not silently
keep its default.

On a host without containers, `host.root` is `/`.

## Privileges

The collector runs as root, or as a privileged container with the host's `/`
mounted at `/host`, because several sources are root-only:

- RAPL energy counters (`energy_uj`) on current kernels;
- SMART: `smartctl` opens the disks under the collector's own `/dev`, so in a
  container it needs the host's devices (`privileged: true`);
- Docker's log directory.

Without those permissions the affected metrics or logs are simply missing.

Running as root, it does not let the jobs it watches steer it:

- **Nomad logs:** `alloc/` is writable by the tasks. The `logs` directory is
  opened without following a symlink, each file is looked up through that open
  directory, and only regular files with a single link are read. A task cannot
  get another file of the host into its logs, through a symlink, a hard link or
  by swapping its `logs` directory.
- **Nomad targets:** a service registration's address is the job's to choose,
  so a target is only scraped at an address of its own allocation (see
  [Sources](#sources)), and a redirect in its answer is not followed. A scrape
  token is only sent to an allocation of the job it was left for (see
  [Scrape tokens](#scrape-tokens)).
- **Answers:** a scrape over 32 MiB fails instead of filling the collector's
  memory.

## Sources

**Prometheus endpoints.** Each static target, and with `nomad` every service of
this node tagged `metrics=true`. The path is `/metrics` unless a
`metrics_path=/other` tag says otherwise. Scrapes time out after 5 s, an answer
over 32 MiB fails the scrape, a redirect is not followed (the scrape fails),
and static targets take no authentication. Every
target also gets Prometheus-style `up` and `scrape_duration_seconds`. Histograms
are stored as distributions; summaries as their quantiles plus `_sum`/`_count`.
Samples whose metric name is not `[a-zA-Z_:][a-zA-Z0-9_:]*` are dropped, with a
warning per target at most once an hour.

As Prometheus does, a series is marked stale when it stops being written: missing
from its target's next scrape, after a failed scrape, or when the target is gone
(its allocation stopped; not while Nomad discovery is failing). The same applies
to the host's readers. Markers go to the `stale` table on a best-effort basis: a
batch that cannot be sent is dropped and never spooled, so a schema without that
table holds nothing else up.

What Nomad discovery covers:

- services registered with Nomad's own provider (`provider = "nomad"`), not
  Consul;
- every namespace the token can read (`read-job` on each), or all of them
  without ACLs;
- plain `http://` endpoints, with a bearer token if the service asks for one
  (see [Scrape tokens](#scrape-tokens));
- addresses of the service's own allocation: its address in its group network
  (`address_mode = "alloc"`, any port) or a host address and port the
  allocation was given (`address_mode = "host"` or `"auto"`). A registration
  pointing anywhere else (a custom `address`, another allocation's port, a
  `driver` address) is not scraped, and the collector says so once in its log.
  Reading the allocation needs `read-job` on the namespace.

The service of a discovered target (`job` in PromQL) is its Nomad job ID. The
series also record the Nomad service, task group and allocation index
(`nomad_service`, `nomad_group` and `nomad_alloc_index` in PromQL), so the
replicas and services of one job are separate series. Outside the `default`
namespace they record the namespace too (`nomad_namespace`), so jobs with the
same name in two namespaces stay apart.

**Logs.**

- **Nomad:** with `nomad`, the stdout and stderr files of every allocation on
  the node. The service is the job, and the job, group, task, allocation and
  namespace go in the resource.
- **Docker:** with `docker_dir`, the json-file logs of every container. The
  service is the Compose service label, or the container name.
- **Both at once** when both are configured.

The first run starts at the end of the existing files. The level is taken from
JSON logs (`level`, `severity`, …) or from the text, and JSON logs keep their
keys as attributes, up to 64: nested objects become dotted keys
(`question.name`) down to four levels, and arrays stay as JSON text. Bodies are
stored up to 64 KiB.

A Nomad task that logs plain text can have it parsed too. Its
`atalaya.log_regex` meta key (or, failing that, its group's or job's) holds one
regular expression per line. The named groups of the first pattern a line
matches become its attributes, and a group named `level` also sets the level.
JSON lines are unaffected.

The patterns come from whoever submits the job, so their cost is bounded:

- **Count:** only a task's first 8 lines are read. A job holds at most 16
  patterns on a node, and the node at most 32 in use. The same text is
  compiled once for every allocation.
- **Size:** each pattern compiles to at most 32 KiB, and patterns only see the
  first 4 KiB of a line.
- **Time:** in each pass (every 2 s), a job's lines get 50 ms of matching, and
  the node's lines 200 ms in all. The rest of that pass's lines go without
  pattern attributes, and each pass starts at a different allocation.

A dispatched or periodic job's children count as their parent job.

A pattern that does not compile, or is past those limits, is skipped with a
warning in the collector's log. A pattern that only lacked room on the node is
tried again a minute later.

```hcl
task "unbound" {
  # The map form: a key with a dot cannot go in a meta block
  meta = {
    "atalaya.log_regex" = <<-EOT
      reply: (?P<client>\S+) (?P<qname>\S+) (?P<qtype>\S+) \S+ (?P<rcode>\S+)
      rpz: applied \[(?P<rpz>[^\]]+)\] \S+ (?P<action>\S+) (?P<client>[^@ ]+)@\d+ (?P<qname>\S+)
    EOT
  }
}
```

The syntax is Rust's [regex](https://docs.rs/regex/latest/regex/#syntax) crate,
which matches in linear time.

Over-long lines:

- **Nomad:** a line longer than 4 MiB is cut and the rest skipped, counted in
  `atalaya_collector_log_lines_truncated_total`.
- **Docker:** a line the json-file driver split into chunks is joined up to
  64 KiB, and a single entry of 4 MiB or more is dropped.

Log times are written without a time zone, so ClickHouse must run in UTC (the
default of the official image).

**Syslog.** With `syslog`, lines over UDP, or over TCP one per line (no octet
counting, no TLS):

- **Headers:** RFC 3164 and RFC 5424.
- **Bodies:** CEF and `KEY=value` bodies (netfilter's `IN= OUT= SRC= …`) also
  become attributes.
- **Host:** the header's hostname, or the sender's IP. Anyone can claim any
  hostname or severity; the address the message really came from is always in
  the resource, as `source.ip`.
- **Time:** when the line arrived.
- **TCP limits:** a line over 64 KiB, or 15 minutes without one, closes the
  connection, and at most 256 are open at once, 16 of them from one address
  (one /64 in IPv6); more are refused until one closes. UDP datagrams are 64 KiB
  at most anyway.

There is no authentication: listen only where the senders are trusted.

**Host metrics** (service `host`), from sysfs:

| Metric | What |
|---|---|
| `host_temperature_celsius` | Every hwmon temperature: CPU package and cores, NVMe, memory modules, chipset, NIC, GPU |
| `host_fan_rpm`, `host_voltage_volts`, `host_current_amperes` | Fans and electrical sensors |
| `host_power_watts`, `host_frequency_hertz`, `host_energy_joules_total` | Power, clocks and energy reported by sensors (e.g. the GPU) |
| `host_rapl_energy_joules_total{zone}` | CPU energy per RAPL domain; `rate()` gives watts |
| `host_gpu_busy_ratio`, `host_gpu_memory_{used,total}_bytes{pool}` | AMD GPU (amdgpu) load and VRAM/GTT memory |
| `host_power_supply_online`, `host_battery_*` | Mains and USB-C adapters, and batteries |
| `host_memory_ecc_errors_total{type}` | Corrected and uncorrected ECC errors (EDAC) |

Some probes are skipped:

- **Temperatures at or beyond -40 °C or 127 °C:** the "no sensor" values of
  several chips.
- **Temperature, fan, voltage and current sensors that have only read 0:**
  skipped until they show a signal.

**Disk health** (service `host`), from `smartctl --json` once per interval,
never waking a sleeping disk.

`host_disk_standby` and `host_disk_smart_up` carry `device`. Every other disk
series also carries `model`, `serial` and `kind` (hdd, ssd or nvme):

- `host_disk_smart_healthy` and `host_disk_temperature_celsius`;
- power-on time and cycles, capacity, and `host_disk_endurance_used_ratio`;
- ATA attributes (`host_disk_ata_attribute_{raw,value,threshold}`);
- the NVMe health log (`host_nvme_*`): critical warning, spare, bytes read and
  written, media errors, error log entries, unsafe shutdowns and time over
  temperature.

**Time synchronization** (service `host`), from chronyd's command port on every
scrape. chronyd answers it on localhost only, so the collector needs the host's
network; `host_chrony_up` is 0 on a host without chronyd.

- `host_chrony_synchronized`, `host_chrony_stratum` and
  `host_chrony_local_reference` (1 in orphan mode, with no real source);
- `host_chrony_system_time_offset_seconds` (positive when the clock is ahead),
  `_rms_offset_seconds`, `_frequency_ppm`, `_reference_age_seconds` and
  `_max_error_seconds`;
- per source (`source`, and `mode`: server, peer or refclock):
  `host_chrony_source_state` (0 selected, 1 not selectable, 2 falseticker,
  3 jittery, 4 combined, 5 not combined), `_stratum`, `_reachability_ratio`,
  `_last_sample_age_seconds`, `_offset_seconds`, `_offset_error_seconds` and
  `_std_dev_seconds`;
- as an NTP server, `host_chrony_server_ntp_requests_total` and
  `_ntp_dropped_total`, from chrony 4.7 when chrony.conf opens the command. The
  directive replaces the default list, so it repeats it:
  `opencommands activity manual rtcdata smoothing sourcename sources sourcestats tracking serverstats`.

**Self metrics** (service `atalaya-collector`):

- `atalaya_collector_points_total`, `_log_lines_total`, `_syslog_lines_total`
  and `_log_lines_truncated_total`;
- `_scrape_errors_total`;
- `_rows_sent_total`, `_batches_sent_total` and `_send_errors_total`;
- `_spooled_batches_total`, `_spool_bytes`, `_dropped_batches_total` and
  `_dropped_rows_total`.

## Scrape tokens

A service whose `/metrics` asks for a bearer token tags itself
`metrics_token=<name>`, and the collector sends the token in the file
`<scrape_tokens>/<namespace>/<job>/<name>`. The namespace and job are those of
the service's allocation as Nomad reports it, the parent job for a dispatched
or periodic one, so a job can only get the token left for that job, and only at
an address of its own allocation. The name is a plain file name (letters,
digits, `-`, `_` and `.`, not starting with a dot).

The file is read on every scrape, so a rotated token is used without a
restart. A target whose token is missing, empty or unreadable is not scraped:
its `up` is 0 and the reason, with the file but never the token, goes to the
collector's log. A target that asks for a token without `scrape_tokens` set is
not scraped either, and the collector says so once. With Nomad, render the
files from variables into the task's secrets directory:

```hcl
template {
  destination = "${NOMAD_SECRETS_DIR}/scrape/my-namespace/my-job/metrics"
  change_mode = "noop"
  perms       = "0400"
  data        = "{{ with nomadVar \"nomad/jobs/atalaya-collector/my-job\" }}{{ .token }}{{ end }}"
}
```

## Metric rules

Rules run on every scrape before anything is stored:

```yaml
rules:
  allow:                       # per service: keep only matching metrics
    - service: clickhouse
      keep: ['ClickHouseMetrics_(Query|Merge).*', 'ClickHouseAsyncMetrics_Disk.*']
  drop: ['go_gc_.*']           # never store these metrics
  drop_series:                 # drop one label value of a metric
    - { metric: node_systemd_unit_state, label: state, value: '(activating|deactivating|inactive)' }
  aggregate:                   # sum away labels (per core → per host)
    - { metric: node_cpu_seconds_total, without: [cpu] }
  slow:                        # send these less often
    interval: 5m
    metrics: ['node_filesystem_size_bytes']
```

Expressions are anchored regular expressions, and histograms match by their
base name. A service without an `allow` entry is not filtered, and `up` and
`scrape_duration_seconds` are added after the rules.

## Sending to Victoria

With a `victoria` section the collector also writes to VictoriaMetrics and
VictoriaLogs, alone or next to ClickHouse (both at once, to move from one to the
other). Each point carries the labels the server's PromQL engine gives its
series: `job` is the service, `instance` the host, every other resource key a
label with `_` for `.` (`nomad_group`, `nomad_alloc_index`, `nomad_service`), and
an exporter label that clashes with `job` or `instance` becomes `exported_job` or
`exported_instance`. So the same PromQL reads the same series from atalaya or
from VictoriaMetrics. A distribution becomes `<metric>_bucket{le}`, `_sum` and
`_count`, with `le` written as the server writes it.

A log line keeps its service as `job` (the same label as the metrics), its host,
stream and level, and its resource and attribute keys as they are, dotted, the
way VictoriaLogs flattens JSON (`nomad.job`, `nomad.task`, `http.response.status_code`).
An attribute named like one of those fields keeps its value as `attr.<key>`. The
log streams are `job`, `host`, `nomad.group`, `nomad.task` and `stream`.

Staleness markers and metric descriptors are ClickHouse's and are not sent to
Victoria. With both destinations, `atalaya_collector_victoria_*` counts what goes
to Victoria (rows sent, send errors, queued and dropped batches, queue size).

## Delivery

Rows are kept in memory per table and sent, gzip-compressed, every
`flush_interval`. Each destination has its own disk queue: ClickHouse in
`state_dir/spool`, VictoriaMetrics and VictoriaLogs in
`state_dir/spool-victoria/metrics` and `.../logs`, so one being down does not hold
the others up.

- **Sending fails:** a network error, a 5xx, a timeout (408), a rate limit (429),
  or ClickHouse refusing the credentials or not knowing the database or table
  (401, 403, 404). The batch goes to the disk queue, which is retried in order
  before anything new.
- **The queue passes `max_spool_mb`:** the oldest batches are dropped and
  counted.
- **ClickHouse rejects a batch for its content** (any other 4xx): a new batch is
  dropped and counted, and a queued one is moved to `state_dir/spool/rejected/`
  for inspection. That directory is not counted in `max_spool_mb`, and nothing
  cleans it.

The guarantees differ by source:

- **Nomad and Docker logs** are at-least-once. A file position is saved only
  after the lines read up to it are in every destination or in its disk queue. A crash
  re-reads from the last saved position, so a batch may arrive twice.
- **Metrics, SMART, self metrics and syslog** are best-effort. They stay in
  memory until the next flush, so a crash or a `SIGKILL` loses up to one
  `flush_interval`. If sending stalls, memory is capped at 500,000 rows per
  table and the oldest are dropped and counted.

On `SIGTERM` the collector stops reading, finishes the send in flight and sends
what is pending. Each send times out after 60 s.

The HTTP client trusts the standard public certificate authorities, so an
`https://` URL with a private CA is not supported.
