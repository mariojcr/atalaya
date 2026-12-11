# Alerts

Rules live in `alerts.yaml` (next to the dashboards directory, or
`ATALAYA_ALERTS`). The server evaluates them every `defaults.every`,
`ATALAYA_NOW_DELAY` behind the clock like the dashboards, re-reading the file each time. An invalid file
keeps the previous rules and shows the error on the alerts page.

```yaml
defaults:
  every: 30s          # evaluation interval
  for: 5m             # how long a condition must hold before firing
  group_wait: 30s     # notifications that happen within this window go together
  notify: [default]   # channels used by rules without their own `notify`
  lang: en            # language of the rules' texts in notifications: en | es

channels:
  default:
    type: log         # the server's log
  phone:
    type: ntfy
    url_env: ATALAYA_NTFY_URL       # https://ntfy.sh/my-topic
    token_env: ATALAYA_NTFY_TOKEN   # optional
  # telegram: { type: telegram, bot_token_env: …, chat_id_env: … }
  # hook:     { type: webhook, url_env: … }   POSTs a JSON with the alerts
  # team:     { type: slack, url_env: ATALAYA_SLACK_WEBHOOK_URL }   a Slack incoming webhook

rules:
  - id: disk-full
    title: { en: "Disk almost full", es: "Disco casi lleno" }
    severity: warning                 # info | warning | critical
    expr: '100 * (1 - node_filesystem_avail_bytes / node_filesystem_size_bytes) > 90'
    for: 10m
    summary: { en: "{{mountpoint}} on {{instance}} at {{value}} %", es: "{{mountpoint}} en {{instance}} al {{value}} %" }
    notify: [phone]
  - id: app-errors
    title: "Errors in my-app"
    kind: logs
    filters: ["service:my-app", "level:ERROR"]   # same syntax as the logs explorer
    window: 10m
    threshold: 20
    severity: warning
```

## Rule types

- **PromQL** (`expr`): every series the instant query returns is one alert,
  identified by its labels (`labels: [...]` limits which labels count).
  `up{job="node-exporter"} == 0` gives one alert per host that is down.
- **Logs** (`kind: logs`): fires when the number of lines matching `filters` in
  `window` reaches `threshold`.

`summary` substitutes `{{label}}` and `{{value}}`; without one, the alert shows
its value. Texts are a string or `{en, es}`.

## Lifecycle

```mermaid
stateDiagram-v2
    direction LR
    [*] --> pending: condition holds
    pending --> firing: held for `for`
    pending --> [*]: condition clears (no notification)
    firing --> resolved: condition clears
    resolved --> [*]
    note right of firing: notifies (unless silenced)
    note right of resolved: notifies (unless silenced)
```

An alert goes through *pending* (the condition holds, but not yet for `for`),
*firing* and *resolved*. Every transition is appended to
`ATALAYA_DATA/alerts/history.jsonl` (rotated at 8 MiB) and shown on the
timeline. The state survives restarts (`alerts/state.json`).

Silences match a rule and/or labels until an end time, with a comment. Silenced
alerts are still evaluated and visible, they just do not notify. Manage them on
the alerts page or through the API.

## Notifications

Transitions are queued per channel in a persistent outbox
(`ATALAYA_DATA/alerts/outbox.json`) and delivered by their own loop, so a slow
channel never delays evaluation. A failed delivery is retried with growing
waits (30 s, 90 s… up to 1 h) and given up after 24 attempts, with an error in
the log. Delivery is at-least-once.

Secrets never go in the YAML: a channel names the environment variables that
hold them (`url_env`, `token_env`, `bot_token_env`, `chat_id_env`). The alerts
page shows whether each channel has its variables. `ATALAYA_PUBLIC_URL` adds a
link to the UI to every notification. Notifications are sent on transitions;
there are no periodic reminders for alerts that stay firing.

`defaults.lang` picks the language of the rules' texts (title, summary and
runbook) in every channel; a text without that language falls back to `en`.
Atalaya's own words (`firing`, `resolved`, Slack's field names) stay in English.

### Webhook

A `webhook` channel POSTs each batch as JSON:

```jsonc
{
  "status": "firing",                  // firing | resolved | mixed
  "title": "atalaya · 1 warning firing",
  "text": "🟠 Disk full (instance=host-1,mountpoint=/)\n   / at 91 %",
  "alerts": [{
    "rule": "disk-full", "title": "Disk full", "severity": "warning",
    "state": "firing",                 // or resolved
    "labels": { "instance": "host-1", "mountpoint": "/" },
    "value": 91, "summary": "/ at 91 %",
    "ts": 1765480000,                  // this transition
    "since": 1765479400,               // when it started firing (a resolved one: how long it lasted)
    "runbook": "https://…",            // or null
    "links": { "alerts": "…/#/alerts", "dashboard": "…/#/dashboards/nodes", "logs": "…/#/logs?q=…" },
    "series": [[1765476400, 78.2], [1765476460, 78.3], …],   // firing only: the hour before it fired
    "threshold": { "op": ">", "value": 85 }                  // when the rule compares against a number
  }]
}
```

`links` is empty without `ATALAYA_PUBLIC_URL`; `dashboard` comes from the rule's
`dashboard` and `logs` from its `job` label.

`series` is what a chart of the alert draws: the rule's expression without the
comparison (`disk_used > 85` → `disk_used`) over the hour before it fired, a point
a minute (Unix seconds, value), for that alert's labels. Only firing alerts of
metric rules carry it, up to 10 per batch, and an alert whose query fails goes
without it. `threshold` is that comparison as the series sees it (`85 < x` is
`{"op": ">", "value": 85}`).

### Slack

A `slack` channel posts to a Slack [incoming
webhook](https://api.slack.com/messaging/webhooks): create a Slack app with
*Incoming Webhooks* on, add a webhook to the channel that should get the alerts,
and put its URL in the variable that `url_env` names. The webhook decides the
channel; one Slack channel per Atalaya channel. The URL is a secret: whoever has
it can post to that channel.

Slack gets one message (a card) per alert, not one per batch:

- **Firing**: the severity and title once, then, in an attachment coloured by
  severity, the summary; the alert's labels as fields (`instance` reads Host,
  `job` Service, `mountpoint` Mount point), when it fired as a Slack date (each
  reader sees it in their time zone, with how long ago) and its value; a text
  sparkline of the hour before it fired; and links to the alerts page, the
  rule's `dashboard`, the logs of its service (the `job` label) and its
  `runbook`.
- **Resolved**: one line with how long it lasted, when it fired and resolved,
  and its last value.
- **Flapping**: an alert that fired and resolved within the same batch gets one
  line instead of two cards.

Firing cards go first (worst severity first), then flapping and resolved ones.
A batch sends at most 10 cards, a second apart (the webhook's rate limit); the
rest are counted in a last line. The sparkline draws the rule's expression
without its threshold comparison (`disk_used > 85` draws `disk_used`) for the
series with the alert's labels; if that query fails, the card goes without it.
Notifications carry no mentions.

A rule can name the dashboard to link from its notifications:

```yaml
  - id: havo-queued
    title: havo sandboxes waiting for room
    expr: sum(nomad_nomad_job_summary_queued{parent_id="havo-sandbox"}) > 0
    dashboard: havo-sandbox      # dashboards/havo-sandbox.yaml
```

## API

| Method and path | What |
|---|---|
| `GET /api/v1/alerts` | Rules, their state and instances, channels, silences, outbox size |
| `GET /api/v1/alerts/history?range=7d` | Transitions |
| `POST /api/v1/alerts/{id}/test` | Evaluate one rule now, without touching the state |
| `GET` / `POST /api/v1/alerts/silences` | List or create silences: `rule`, `labels`, `until` (a duration like `2h` or an RFC 3339 date), `comment` |
| `DELETE /api/v1/alerts/silences/{id}` | Remove a silence |
