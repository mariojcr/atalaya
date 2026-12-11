// SPDX-FileCopyrightText: 2026 Mario Campos <https://github.com/mariojcr>
// SPDX-License-Identifier: Apache-2.0

//! Alerts: rules from alerts.yaml evaluated by the server every few seconds,
//! with state (pending → firing → resolved), silences and notifications
//! grouped per channel (ntfy, Telegram, webhook or the log).
//!
//! A rule is either an instant PromQL query (every series it returns is an
//! alert, identified by its labels) or a log filter (fires when the count in
//! the window reaches the threshold). Rules are evaluated ATALAYA_NOW_DELAY
//! before now, like the panels: the time for the collector's data to arrive.
//!
//! State lives in ATALAYA_DATA/alerts/: state.json (instances and silences) and
//! history.jsonl (one line per transition). Channel secrets come from
//! environment variables named in the YAML; they are never written here.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::app::App;
use crate::overview::Text;
use atalaya::ch::Param;
use atalaya::promql::Output;

/// Maximum number of history lines returned (the most recent ones)
const MAX_HISTORY: usize = 5000;

pub type Labels = BTreeMap<String, String>;

#[derive(Deserialize, Default, Clone)]
pub struct Config {
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub channels: BTreeMap<String, Channel>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Deserialize, Clone)]
pub struct Defaults {
    #[serde(default = "d_every")]
    pub every: String,
    #[serde(default = "d_for", rename = "for")]
    pub for_: String,
    #[serde(default = "d_group_wait")]
    pub group_wait: String,
    #[serde(default = "d_notify")]
    pub notify: Vec<String>,
    /// Language of the rules' texts (title, summary, runbook) in notifications: `en` or `es`. A
    /// text without that language falls back to `en`
    #[serde(default = "d_lang")]
    pub lang: String,
}
fn d_lang() -> String {
    "en".into()
}
fn d_every() -> String {
    "30s".into()
}
fn d_for() -> String {
    "5m".into()
}
fn d_group_wait() -> String {
    "30s".into()
}
fn d_notify() -> Vec<String> {
    vec!["default".into()]
}
impl Default for Defaults {
    fn default() -> Self {
        Self {
            every: d_every(),
            for_: d_for(),
            group_wait: d_group_wait(),
            notify: d_notify(),
            lang: d_lang(),
        }
    }
}

/// A notification channel. Secrets are only referenced by environment variable name.
#[derive(Deserialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Channel {
    /// Only writes to the server log (testing, or while no real channel exists)
    Log,
    /// ntfy: full topic URL (https://ntfy.sh/my-topic) and optional token
    Ntfy {
        url_env: String,
        #[serde(default)]
        token_env: Option<String>,
    },
    Telegram {
        bot_token_env: String,
        chat_id_env: String,
    },
    /// POSTs a JSON body with the alerts to the URL
    Webhook {
        url_env: String,
    },
    /// Slack: an incoming webhook URL (https://hooks.slack.com/services/…), which posts to the
    /// channel it was created for
    Slack {
        url_env: String,
    },
}

impl Channel {
    pub fn kind(&self) -> &'static str {
        match self {
            Channel::Log => "log",
            Channel::Ntfy { .. } => "ntfy",
            Channel::Telegram { .. } => "telegram",
            Channel::Webhook { .. } => "webhook",
            Channel::Slack { .. } => "slack",
        }
    }
    /// Environment variables it needs (names are shown, never their values)
    pub fn env_vars(&self) -> Vec<&str> {
        match self {
            Channel::Log => vec![],
            Channel::Ntfy { url_env, token_env } => {
                let mut v = vec![url_env.as_str()];
                if let Some(t) = token_env {
                    v.push(t.as_str());
                }
                v
            }
            Channel::Telegram { bot_token_env, chat_id_env } => vec![bot_token_env.as_str(), chat_id_env.as_str()],
            Channel::Webhook { url_env } | Channel::Slack { url_env } => vec![url_env.as_str()],
        }
    }
    pub fn configured(&self) -> bool {
        self.env_vars().iter().all(|v| std::env::var(v).map(|s| !s.is_empty()).unwrap_or(false))
    }
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}
fn d_sev() -> Severity {
    Severity::Warning
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Metric,
    Logs,
}

#[derive(Deserialize, Clone)]
pub struct Rule {
    pub id: String,
    pub title: Text,
    #[serde(default = "d_sev")]
    pub severity: Severity,
    #[serde(default)]
    pub kind: Kind,
    /// PromQL (kind metric): every series in the result is an alert
    #[serde(default)]
    pub expr: String,
    /// Log filters (kind logs), same syntax as `f=` in /api/v1/logs
    #[serde(default)]
    pub filters: Vec<String>,
    /// Window for log filters (default 10m)
    #[serde(default)]
    pub window: Option<String>,
    /// Count at which a log rule fires
    #[serde(default)]
    pub threshold: Option<f64>,
    /// How long the condition must hold before firing; "0s" fires immediately
    #[serde(default, rename = "for")]
    pub for_: Option<String>,
    /// Labels that make up the alert identity (all of them if unset)
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// Text with {{label}} and {{value}} placeholders; the value if unset
    #[serde(default = "default_summary")]
    pub summary: Text,
    #[serde(default)]
    pub runbook: Option<Text>,
    /// Name of the dashboard to link from notifications (dashboards/<name>.yaml)
    #[serde(default)]
    pub dashboard: Option<String>,
    #[serde(default)]
    pub notify: Option<Vec<String>>,
}

fn default_summary() -> Text {
    Text::One("{{value}}".into())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Reads and validates alerts.yaml. A missing file yields an empty config.
pub fn load_config(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let cfg: Config = serde_saphyr::from_str(&text).with_context(|| format!("{}", path.display()))?;
    validate(&cfg)?;
    Ok(cfg)
}

fn validate(cfg: &Config) -> Result<()> {
    if !["en", "es"].contains(&cfg.defaults.lang.as_str()) {
        bail!("defaults.lang must be en or es, not '{}'", cfg.defaults.lang);
    }
    crate::query::parse_duration(&cfg.defaults.every).context("defaults.every")?;
    crate::query::parse_duration(&cfg.defaults.for_).context("defaults.for")?;
    crate::query::parse_duration(&cfg.defaults.group_wait).context("defaults.group_wait")?;
    for c in &cfg.defaults.notify {
        if !cfg.channels.contains_key(c) {
            bail!("defaults.notify: unknown channel '{c}'");
        }
    }
    let mut seen = std::collections::HashSet::new();
    for r in &cfg.rules {
        if !valid_id(&r.id) {
            bail!("rule with invalid id: '{}'", r.id);
        }
        if !seen.insert(&r.id) {
            bail!("duplicate rule: {}", r.id);
        }
        match r.kind {
            Kind::Metric if r.expr.trim().is_empty() => bail!("rule {}: missing expr", r.id),
            // A typo would otherwise pass as a valid file and fail on every evaluation, with its
            // firing alerts frozen; invalid, the previous rules stay
            Kind::Metric => atalaya::promql::check(&r.expr).with_context(|| format!("rule {}: expr", r.id))?,
            Kind::Logs if r.filters.is_empty() || r.threshold.is_none() => bail!("rule {}: a logs rule needs filters and threshold", r.id),
            _ => {}
        }
        if let Some(f) = &r.for_ {
            crate::query::parse_duration(f).with_context(|| format!("rule {}: for", r.id))?;
        }
        if let Some(w) = &r.window {
            crate::query::parse_duration(w).with_context(|| format!("rule {}: window", r.id))?;
        }
        if let Some(d) = &r.dashboard
            && !valid_id(d)
        {
            bail!("rule {}: invalid dashboard name '{d}'", r.id);
        }
        for c in r.notify.iter().flatten() {
            if !cfg.channels.contains_key(c) {
                bail!("rule {}: unknown channel '{c}'", r.id);
            }
        }
    }
    Ok(())
}

impl Rule {
    pub fn for_secs(&self, d: &Defaults) -> i64 {
        crate::query::parse_duration(self.for_.as_deref().unwrap_or(&d.for_)).unwrap_or(300)
    }
    pub fn window_secs(&self) -> i64 {
        crate::query::parse_duration(self.window.as_deref().unwrap_or("10m")).unwrap_or(600)
    }
    pub fn channels<'a>(&'a self, d: &'a Defaults) -> &'a [String] {
        self.notify.as_deref().unwrap_or(&d.notify)
    }
    pub fn render_summary(&self, lang: &str, labels: &Labels, value: f64) -> String {
        render(self.summary.get(lang), labels, value)
    }
}

pub fn render(text: &str, labels: &Labels, value: f64) -> String {
    let mut out = text.replace("{{value}}", &fmt_value(value));
    for (k, v) in labels {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

pub fn fmt_value(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else if v.abs() >= 100.0 {
        format!("{v:.0}")
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Pending,
    Firing,
}

/// An alert's value in the state, history and outbox files. serde_json writes an infinite or NaN
/// f64 as `null` and then refuses to read it back, so they are written as Prometheus writes them
/// ("+Inf", "-Inf", "NaN"), and a `null` from older files reads as NaN.
mod alert_value {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
        match *v {
            v if v.is_finite() => s.serialize_f64(v),
            v if v.is_nan() => s.serialize_str("NaN"),
            v if v > 0.0 => s.serialize_str("+Inf"),
            _ => s.serialize_str("-Inf"),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(f64),
        Text(String),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        Ok(match Option::<Raw>::deserialize(d)? {
            Some(Raw::Number(v)) => v,
            Some(Raw::Text(t)) => match t.as_str() {
                "+Inf" | "Inf" => f64::INFINITY,
                "-Inf" => f64::NEG_INFINITY,
                _ => f64::NAN,
            },
            None => f64::NAN,
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Instance {
    pub rule: String,
    pub labels: Labels,
    pub phase: Phase,
    /// When it entered the current phase
    pub since: i64,
    #[serde(with = "alert_value")]
    pub value: f64,
    pub last_seen: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Silence {
    pub id: String,
    #[serde(default)]
    pub rule: Option<String>,
    #[serde(default)]
    pub labels: Labels,
    pub until: i64,
    #[serde(default)]
    pub comment: String,
    pub created: i64,
}

impl Silence {
    pub fn matches(&self, rule: &str, labels: &Labels, now: i64) -> bool {
        self.until > now && self.rule.as_deref().is_none_or(|r| r == rule) && self.labels.iter().all(|(k, v)| labels.get(k) == Some(v))
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct RuleStatus {
    pub last_eval: i64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub last_change: Option<i64>,
    #[serde(default)]
    pub matches: usize,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct State {
    /// rule|labels key → instance
    #[serde(default)]
    pub instances: BTreeMap<String, Instance>,
    #[serde(default)]
    pub silences: Vec<Silence>,
    #[serde(default)]
    pub rules: BTreeMap<String, RuleStatus>,
}

/// A state transition: what goes to the history and to notifications
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Transition {
    pub ts: i64,
    pub rule: String,
    pub labels: Labels,
    pub from: String,
    pub to: String,
    #[serde(with = "alert_value")]
    pub value: f64,
    /// When the alert started firing (on a resolution, how long it lasted). None in
    /// transitions written before this field existed
    #[serde(default)]
    pub since: Option<i64>,
}

/// Human-readable labels: a=1,b=2 (not usable as an identity: {a: "x,b=y"}
/// and {a: "x", b: "y"} render the same)
pub fn labels_text(labels: &Labels) -> String {
    labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",")
}

/// Instance identity: rule plus labels as canonical JSON (sorted and escaped,
/// so it is unambiguous)
fn instance_key(rule: &str, labels: &Labels) -> String {
    format!("{rule}|{}", serde_json::to_string(labels).unwrap_or_default())
}

/// One step of a rule's state machine given its evaluation result. Returns the
/// transitions (pending→firing, firing→resolved).
pub fn step(instances: &mut BTreeMap<String, Instance>, rule: &str, matches: &[(Labels, f64)], now: i64, for_secs: i64) -> Vec<Transition> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (labels, value) in matches {
        let key = instance_key(rule, labels);
        seen.insert(key.clone());
        match instances.get_mut(&key) {
            None => {
                let phase = if for_secs <= 0 { Phase::Firing } else { Phase::Pending };
                instances.insert(
                    key,
                    Instance {
                        rule: rule.to_owned(),
                        labels: labels.clone(),
                        phase,
                        since: now,
                        value: *value,
                        last_seen: now,
                    },
                );
                if phase == Phase::Firing {
                    out.push(Transition {
                        ts: now,
                        rule: rule.to_owned(),
                        labels: labels.clone(),
                        from: "inactive".into(),
                        to: "firing".into(),
                        value: *value,
                        since: Some(now),
                    });
                }
            }
            Some(i) => {
                i.value = *value;
                i.last_seen = now;
                if i.phase == Phase::Pending && now - i.since >= for_secs {
                    i.phase = Phase::Firing;
                    i.since = now;
                    out.push(Transition {
                        ts: now,
                        rule: rule.to_owned(),
                        labels: labels.clone(),
                        from: "pending".into(),
                        to: "firing".into(),
                        value: *value,
                        since: Some(now),
                    });
                }
            }
        }
    }
    let gone: Vec<String> = instances
        .iter()
        .filter(|(k, i)| i.rule == rule && !seen.contains(*k))
        .map(|(k, _)| k.clone())
        .collect();
    for k in gone {
        if let Some(i) = instances.remove(&k)
            && i.phase == Phase::Firing
        {
            out.push(Transition {
                ts: now,
                rule: rule.to_owned(),
                labels: i.labels,
                from: "firing".into(),
                to: "resolved".into(),
                value: i.value,
                since: Some(i.since),
            });
        }
    }
    out
}

pub struct Alerts {
    path: PathBuf,
    dir: PathBuf,
    cfg: Mutex<Arc<Config>>,
    cfg_error: Mutex<Option<String>>,
    state: Mutex<State>,
    /// Outbox (on disk as outbox.json): one pending notification per channel
    /// until the channel accepts it
    queue: Mutex<Vec<Pending>>,
    http: reqwest::Client,
    /// Last completed evaluation (for /readyz)
    last_tick: std::sync::atomic::AtomicI64,
    /// Whether a valid alerts.yaml has been read since the start. Until then nothing is evaluated
    /// or delivered: with no rules, the first cycle would drop every stored instance (and later
    /// notify them again as new) and the outbox of every channel
    cfg_loaded: std::sync::atomic::AtomicBool,
}

/// Reads one of the alert files (state, outbox). One that exists but does not parse is moved aside
/// (`<name>.corrupt-<time>`) and logged as an error: it holds what is firing, the silences and the
/// notifications not yet delivered, and the next save would overwrite it
fn read_or_set_aside<T: serde::de::DeserializeOwned + Default>(dir: &Path, name: &str) -> T {
    let path = dir.join(name);
    let Ok(text) = std::fs::read_to_string(&path) else { return T::default() };
    match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            let aside = dir.join(format!("{name}.corrupt-{}", now()));
            match std::fs::rename(&path, &aside) {
                Ok(()) => tracing::error!("alerts/{name}: {e}; moved aside to {}, starting empty", aside.display()),
                Err(re) => tracing::error!("alerts/{name}: {e}; could not move it aside ({re}), starting empty"),
            }
            T::default()
        }
    }
}

/// A notification waiting to be delivered to a channel. At-least-once delivery:
/// if the process dies between sending and removal, it is resent on startup.
#[derive(Serialize, Deserialize, Clone)]
struct Pending {
    id: u64,
    /// When it was queued (counts towards group_wait)
    queued: i64,
    channel: String,
    tr: Transition,
    #[serde(default)]
    attempts: u32,
    /// Not before this time (growing backoff after a failure)
    #[serde(default)]
    next_try: i64,
}

/// Retries for a failing channel: 30 s, 90 s, 4.5 min… up to 1 h between attempts
const MAX_ATTEMPTS: u32 = 24;

/// History rotates to history.1.jsonl past this size (about 40,000 transitions)
const HISTORY_ROTATE_BYTES: u64 = 8 << 20;

fn backoff(attempts: u32) -> i64 {
    (30 * 3_i64.pow(attempts.min(6))).min(3600)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The message of a caught panic (`panic!` with a literal or with format arguments)
fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into())
}

impl Alerts {
    pub fn new(path: PathBuf, data_dir: &Path) -> Self {
        let dir = data_dir.join("alerts");
        let mut state: State = read_or_set_aside(&dir, "state.json");
        // Recompute keys with the current format (older files used a=1,b=2) so
        // a firing alert keeps its identity across upgrades
        state.instances = std::mem::take(&mut state.instances)
            .into_values()
            .map(|i| (instance_key(&i.rule, &i.labels), i))
            .collect();
        let (cfg, cfg_error) = match load_config(&path) {
            Ok(c) => (c, None),
            Err(e) => {
                tracing::error!("alerts: {e:#}; nothing is evaluated or delivered until the file is valid");
                (Config::default(), Some(format!("{e:#}")))
            }
        };
        let cfg_loaded = std::sync::atomic::AtomicBool::new(cfg_error.is_none());
        let outbox: Vec<Pending> = read_or_set_aside(&dir, "outbox.json");
        Self {
            path,
            dir,
            cfg: Mutex::new(Arc::new(cfg)),
            cfg_error: Mutex::new(cfg_error),
            state: Mutex::new(state),
            queue: Mutex::new(outbox),
            http: reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap_or_default(),
            last_tick: std::sync::atomic::AtomicI64::new(0),
            cfg_loaded,
        }
    }

    fn cfg_loaded(&self) -> bool {
        self.cfg_loaded.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn config(&self) -> Arc<Config> {
        self.cfg.lock().await.clone()
    }

    /// Rereads alerts.yaml; if invalid, keeps the previous config and records the error
    async fn reload(&self) {
        match load_config(&self.path) {
            Ok(c) => {
                *self.cfg.lock().await = Arc::new(c);
                *self.cfg_error.lock().await = None;
                self.cfg_loaded.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let mut cur = self.cfg_error.lock().await;
                if cur.as_deref() != Some(&msg) {
                    tracing::warn!("alerts: {msg}");
                }
                *cur = Some(msg);
            }
        }
    }

    fn persist(&self, state: &State) {
        if let Err(e) = (|| -> Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            let p = self.dir.join("state.json");
            let tmp = self.dir.join("state.json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
            std::fs::rename(&tmp, &p)?;
            Ok(())
        })() {
            tracing::warn!("alerts: saving state: {e:#}");
        }
    }

    fn persist_outbox(&self, q: &[Pending]) {
        if let Err(e) = (|| -> Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            let tmp = self.dir.join("outbox.json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(q)?)?;
            std::fs::rename(&tmp, self.dir.join("outbox.json"))?;
            Ok(())
        })() {
            tracing::warn!("alerts: saving outbox: {e:#}");
        }
    }

    fn append_history(&self, transitions: &[Transition]) {
        if transitions.is_empty() {
            return;
        }
        if let Err(e) = (|| -> Result<()> {
            use std::io::Write;
            std::fs::create_dir_all(&self.dir)?;
            // Rotate so the file does not grow unbounded (one previous file is kept)
            let path = self.dir.join("history.jsonl");
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > HISTORY_ROTATE_BYTES) {
                std::fs::rename(&path, self.dir.join("history.1.jsonl"))?;
            }
            let mut f = std::fs::OpenOptions::new().append(true).create(true).open(&path)?;
            for t in transitions {
                writeln!(f, "{}", serde_json::to_string(t)?)?;
            }
            Ok(())
        })() {
            tracing::warn!("alerts: saving history: {e:#}");
        }
    }

    /// Stored transitions with ts in [start, end], from the current and the
    /// previously rotated history; the most recent MAX_HISTORY if there are more
    pub fn history(&self, start: i64, end: i64) -> Vec<Transition> {
        let mut out: Vec<Transition> = ["history.1.jsonl", "history.jsonl"]
            .iter()
            .filter_map(|f| std::fs::read_to_string(self.dir.join(f)).ok())
            .flat_map(|text| {
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Transition>(l).ok())
                    .filter(|t| t.ts >= start && t.ts <= end)
                    .collect::<Vec<_>>()
            })
            .collect();
        let skip = out.len().saturating_sub(MAX_HISTORY);
        out.drain(..skip);
        out
    }

    pub async fn evaluate(&self, app: &App, rule: &Rule) -> Result<Vec<(Labels, f64)>> {
        let at = now() - crate::app::now_delay();
        match rule.kind {
            Kind::Metric => {
                let r = app.promql.instant_for_alerts(&rule.expr, at).await?;
                let mut out = Vec::new();
                match r.output {
                    Output::Matrix(m) => {
                        for (labels, pts) in m {
                            let Some(&(_, v)) = pts.last() else { continue };
                            if v.is_nan() {
                                continue;
                            }
                            let mut l: Labels = labels.into_iter().filter(|(k, _)| k != "__name__").collect();
                            if let Some(keep) = &rule.labels {
                                l.retain(|k, _| keep.contains(k));
                            }
                            out.push((l, v));
                        }
                    }
                    Output::Scalar(s) => {
                        if let Some(&(_, v)) = s.last()
                            && !v.is_nan()
                        {
                            out.push((Labels::new(), v));
                        }
                    }
                    Output::Str(_) => bail!("the expression returns a string"),
                }
                // Two series with the same identity (after trimming labels): keep the larger
                out.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
                out.dedup_by(|a, b| a.0 == b.0);
                Ok(out)
            }
            Kind::Logs => {
                let window = rule.window_secs();
                if let Some(vl) = &app.vlogs {
                    let filter = format!("{} {}", crate::vlogs::time_range(at - window, at), crate::vlogs::filters(&rule.filters)?);
                    let n = vl.count(&filter).await? as f64;
                    return Ok(if n >= rule.threshold.unwrap_or(f64::INFINITY) {
                        vec![(Labels::new(), n)]
                    } else {
                        vec![]
                    });
                }
                let mut params: Vec<Param> = vec![("start".into(), (at - window).to_string()), ("end".into(), at.to_string())];
                let mut conds =
                    vec!["Time >= fromUnixTimestamp64Milli({start:Int64} * 1000) AND Time < fromUnixTimestamp64Milli({end:Int64} * 1000)".to_owned()];
                conds.extend(crate::logsearch::filters_sql(&rule.filters, &mut params)?);
                let sql = format!("SELECT count() AS n FROM {}.logs WHERE {}", app.db, conds.join(" AND "));
                let rows = app.ch.rows(&sql, &params).await?;
                let n = rows.first().and_then(|r| r["n"].as_f64()).unwrap_or(0.0);
                Ok(if n >= rule.threshold.unwrap_or(f64::INFINITY) {
                    vec![(Labels::new(), n)]
                } else {
                    vec![]
                })
            }
        }
    }

    /// One cycle: reload config, evaluate, update state and queue notifications
    pub async fn tick(&self, app: &App) {
        self.reload().await;
        if !self.cfg_loaded() {
            // The state stays as it was (see cfg_loaded), and /readyz says so
            return;
        }
        let cfg = self.config().await;
        let t = now();
        let mut transitions = Vec::new();
        let mut state = self.state.lock().await.clone();
        state.silences.retain(|s| s.until > t);
        let known: std::collections::HashSet<&str> = cfg.rules.iter().map(|r| r.id.as_str()).collect();
        state.instances.retain(|_, i| known.contains(i.rule.as_str()));
        state.rules.retain(|k, _| known.contains(k.as_str()));
        for rule in &cfg.rules {
            let status = state.rules.entry(rule.id.clone()).or_default();
            status.last_eval = t;
            // A panic while evaluating a rule (in the PromQL engine, say) is that rule's error: it
            // must not stop the others, nor the loop, which nothing would restart
            let evaluated = std::panic::AssertUnwindSafe(self.evaluate(app, rule))
                .catch_unwind()
                .await
                .unwrap_or_else(|p| Err(anyhow::anyhow!("evaluation panicked: {}", panic_message(&*p))));
            match evaluated {
                Ok(matches) => {
                    status.error = None;
                    status.matches = matches.len();
                    let tr = step(&mut state.instances, &rule.id, &matches, t, rule.for_secs(&cfg.defaults));
                    if !tr.is_empty() {
                        status.last_change = Some(t);
                    }
                    transitions.extend(tr);
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if status.error.as_deref() != Some(&msg) {
                        tracing::warn!("alert {}: {msg}", rule.id);
                    }
                    status.error = Some(msg);
                }
            }
        }
        self.append_history(&transitions);
        self.finish_cycle(&cfg, state, transitions, t).await;
        self.last_tick.store(t, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn last_tick(&self) -> Option<i64> {
        Some(self.last_tick.load(std::sync::atomic::Ordering::Relaxed)).filter(|t| *t > 0)
    }

    /// Ends a cycle: stores the evaluated state and queues notifications.
    async fn finish_cycle(&self, cfg: &Config, mut state: State, transitions: Vec<Transition>, t: i64) {
        // Evaluation ran on a copy without holding the state lock. Silences may
        // have changed meanwhile through the API: the current ones win over the
        // copy's, both for persisting and for deciding what to notify.
        let notify: Vec<Transition> = {
            let mut cur = self.state.lock().await;
            state.silences = std::mem::take(&mut cur.silences);
            state.silences.retain(|s| s.until > t);
            self.persist(&state);
            let notify = transitions
                .into_iter()
                .filter(|tr| !state.silences.iter().any(|s| s.matches(&tr.rule, &tr.labels, t)))
                .collect();
            *cur = state;
            notify
        };
        if !notify.is_empty() {
            let mut q = self.queue.lock().await;
            let mut id = q.iter().map(|p| p.id).max().unwrap_or(0);
            for tr in notify {
                let Some(rule) = cfg.rules.iter().find(|r| r.id == tr.rule) else { continue };
                for c in rule.channels(&cfg.defaults) {
                    id += 1;
                    q.push(Pending {
                        id,
                        queued: t,
                        channel: c.clone(),
                        tr: tr.clone(),
                        attempts: 0,
                        next_try: 0,
                    });
                }
            }
            self.persist_outbox(&q);
        }
    }

    /// Delivers pending notifications, separately from evaluation: per channel,
    /// once the oldest has waited group_wait. A failure leaves them in the
    /// outbox with growing backoff; they only leave once delivered (or after
    /// MAX_ATTEMPTS, with a log entry).
    pub async fn deliver(&self, engine: Option<&atalaya::promql::Backend>) {
        if !self.cfg_loaded() {
            // Without a valid config every channel would look gone and its outbox be dropped
            return;
        }
        let cfg = self.config().await;
        let wait = crate::query::parse_duration(&cfg.defaults.group_wait).unwrap_or(30);
        let t = now();
        let ready: BTreeMap<String, Vec<Pending>> = {
            let q = self.queue.lock().await;
            let mut by: BTreeMap<String, Vec<Pending>> = BTreeMap::new();
            for p in q.iter().filter(|p| p.next_try <= t) {
                by.entry(p.channel.clone()).or_default().push(p.clone());
            }
            by.retain(|_, ps| ps.iter().map(|p| p.queued).min().unwrap_or(t) + wait <= t);
            by
        };
        for (name, ps) in ready {
            let ids: Vec<u64> = ps.iter().map(|p| p.id).collect();
            // What went through (or can never go through) and, if the rest did not, why
            let (done, failed): (Vec<u64>, Option<(&str, anyhow::Error)>) = match cfg.channels.get(&name) {
                None => {
                    tracing::warn!("alerts: channel {name} no longer exists; dropping {} notifications", ids.len());
                    (ids.clone(), None)
                }
                Some(ch) => {
                    let trs: Vec<&Transition> = ps.iter().map(|p| &p.tr).collect();
                    match ch {
                        // Slack gets a card per alert, with a sparkline of what made it fire. Only
                        // the cards that did not go through are retried
                        Channel::Slack { url_env } => match env_required(url_env) {
                            Err(e) => (vec![], Some((ch.kind(), e))),
                            Ok(url) => {
                                let sparks = match engine {
                                    Some(e) => slack_sparks(e, &cfg, &trs).await,
                                    None => HashMap::new(),
                                };
                                let base = std::env::var("ATALAYA_PUBLIC_URL").ok().filter(|b| !b.is_empty());
                                let cards = slack_cards_for(&cfg, &trs, &sparks, base.as_deref());
                                let card_values: Vec<&Value> = cards.iter().map(|c| &c.0).collect();
                                let out = send_slack(&self.http, &url, &card_values).await;
                                for r in &out.rejected {
                                    tracing::error!("alerts: channel {name}: Slack rejected a card, dropped: {r}");
                                }
                                let done = cards[..out.done].iter().flat_map(|c| c.1.iter().map(|&i| ps[i].id)).collect();
                                (done, out.error.map(|e| (ch.kind(), e)))
                            }
                        },
                        _ => {
                            // A webhook also gets the hour before each alert fired, to draw it
                            let series = match (ch, engine) {
                                (Channel::Webhook { .. }, Some(e)) => alert_series(e, &cfg, &trs, SERIES_STEP).await,
                                _ => HashMap::new(),
                            };
                            let msg = Message::build(&cfg, &trs, &cfg.defaults.lang, &series);
                            match send(&self.http, ch, &msg).await {
                                Ok(()) => (ids.clone(), None),
                                Err(e) => (vec![], Some((ch.kind(), e))),
                            }
                        }
                    }
                }
            };
            let mut q = self.queue.lock().await;
            q.retain(|p| !done.contains(&p.id));
            if let Some((kind, e)) = failed {
                let rest: Vec<u64> = ids.iter().copied().filter(|id| !done.contains(id)).collect();
                for p in q.iter_mut().filter(|p| rest.contains(&p.id)) {
                    p.attempts += 1;
                    p.next_try = t + backoff(p.attempts);
                }
                let attempts = q.iter().filter(|p| rest.contains(&p.id)).map(|p| p.attempts).max().unwrap_or(0);
                tracing::warn!("alerts: channel {name} ({kind}), attempt {attempts}: {e:#}");
                let before = q.len();
                q.retain(|p| p.attempts < MAX_ATTEMPTS);
                if q.len() != before {
                    tracing::error!(
                        "alerts: channel {name}: dropped {} notifications after {MAX_ATTEMPTS} attempts",
                        before - q.len()
                    );
                }
            }
            self.persist_outbox(&q);
        }
    }

    /// Notifications waiting for delivery (for the alerts view)
    pub async fn pending(&self) -> usize {
        self.queue.lock().await.len()
    }

    pub async fn snapshot(&self, lang: &str) -> Value {
        let cfg = self.config().await;
        let state = self.state.lock().await.clone();
        let t = now();
        // firing/pending/ok/error count rules; silenced counts silenced firing instances
        let mut counts = json!({ "firing": 0, "pending": 0, "silenced": 0, "ok": 0, "error": 0 });
        let bump = |counts: &mut Value, k: &str, n: i64| counts[k] = json!(counts[k].as_i64().unwrap_or(0) + n);
        let rules: Vec<Value> = cfg
            .rules
            .iter()
            .map(|r| {
                let st = state.rules.get(&r.id).cloned().unwrap_or_default();
                let instances: Vec<Value> = state
                    .instances
                    .values()
                    .filter(|i| i.rule == r.id)
                    .map(|i| {
                        let silenced = state.silences.iter().any(|s| s.matches(&r.id, &i.labels, t));
                        json!({ "labels": i.labels, "phase": i.phase, "since": i.since, "value": i.value, "silenced": silenced,
                                "summary": r.render_summary(lang, &i.labels, i.value) })
                    })
                    .collect();
                let firing = instances.iter().filter(|i| i["phase"] == "firing").count();
                let unsilenced = instances.iter().filter(|i| i["phase"] == "firing" && i["silenced"] == false).count();
                let pending = instances.iter().filter(|i| i["phase"] == "pending").count();
                let rule_state = if st.error.is_some() {
                    "error"
                } else if firing > 0 && unsilenced == 0 {
                    "silenced"
                } else if firing > 0 {
                    "firing"
                } else if pending > 0 {
                    "pending"
                } else {
                    "ok"
                };
                bump(&mut counts, if rule_state == "silenced" { "ok" } else { rule_state }, 1);
                bump(&mut counts, "silenced", (firing - unsilenced) as i64);
                json!({
                    "id": r.id, "title": r.title.get(lang), "severity": r.severity, "kind": r.kind,
                    "expr": if r.kind == Kind::Metric { Some(&r.expr) } else { None }, "filters": r.filters, "window": r.window_secs(), "threshold": r.threshold,
                    "for": r.for_secs(&cfg.defaults), "notify": r.channels(&cfg.defaults), "runbook": r.runbook.as_ref().map(|x| x.get(lang)),
                    "state": rule_state, "error": st.error, "last_eval": st.last_eval, "last_change": st.last_change, "matches": st.matches,
                    "instances": instances,
                })
            })
            .collect();
        let channels: Vec<Value> = cfg
            .channels
            .iter()
            .map(|(n, c)| json!({ "name": n, "type": c.kind(), "env": c.env_vars(), "configured": c.configured() }))
            .collect();
        json!({
            "time": t, "config_error": *self.cfg_error.lock().await, "every": cfg.defaults.every, "counts": counts,
            "rules": rules, "channels": channels, "silences": state.silences, "outbox": self.pending().await,
        })
    }

    /// Transitions in the range, with the rule's texts
    pub async fn history_json(&self, start: i64, end: i64, lang: &str) -> Vec<Value> {
        let cfg = self.config().await;
        let mut v: Vec<Value> = self
            .history(start, end)
            .into_iter()
            .map(|tr| {
                let rule = cfg.rules.iter().find(|r| r.id == tr.rule);
                json!({
                    "ts": tr.ts, "rule": tr.rule, "labels": tr.labels, "from": tr.from, "to": tr.to, "value": tr.value,
                    "title": rule.map(|r| r.title.get(lang).to_owned()).unwrap_or_else(|| tr.rule.clone()),
                    "severity": rule.map(|r| r.severity),
                    "summary": rule.map(|r| r.render_summary(lang, &tr.labels, tr.value)).unwrap_or_default(),
                })
            })
            .collect();
        v.sort_by_key(|x| std::cmp::Reverse(x["ts"].as_i64().unwrap_or(0)));
        v
    }

    pub async fn events(&self, start: i64, end: i64, lang: &str) -> Vec<Value> {
        self.history_json(start, end, lang)
            .await
            .into_iter()
            .filter(|h| h["to"] == "firing" || h["to"] == "resolved")
            .map(|h| {
                let labels = h["labels"].as_object().cloned().unwrap_or_default();
                let who: Vec<String> = ["instance", "job", "mountpoint", "task"]
                    .iter()
                    .filter_map(|k| labels.get(*k).and_then(|v| v.as_str()).map(str::to_owned))
                    .collect();
                let firing = h["to"] == "firing";
                json!({
                    "time": h["ts"], "type": if firing { "alert_firing" } else { "alert_resolved" }, "severity": h["severity"],
                    "service": labels.get("job").and_then(|v| v.as_str()).unwrap_or(""), "host": labels.get("instance").and_then(|v| v.as_str()).unwrap_or(""),
                    "rule": h["rule"],
                    "title": format!("{}{}{}", h["title"].as_str().unwrap_or(""), if who.is_empty() { "" } else { " · " }, who.join(" ")),
                    "detail": if firing { h["summary"].as_str().unwrap_or("").to_owned() } else { tr_resolved(lang).to_owned() },
                })
            })
            .collect()
    }

    pub async fn silences(&self) -> Vec<Silence> {
        let t = now();
        self.state.lock().await.silences.iter().filter(|s| s.until > t).cloned().collect()
    }

    pub async fn add_silence(&self, rule: Option<String>, labels: Labels, until: i64, comment: String) -> Result<Silence> {
        if let Some(r) = &rule
            && !valid_id(r)
        {
            bail!("invalid rule");
        }
        if until <= now() {
            bail!("the silence would already be expired");
        }
        let s = Silence {
            id: format!("s-{:x}{:x}", now(), rand_u16()),
            rule,
            labels,
            until,
            comment: comment.chars().take(200).collect(),
            created: now(),
        };
        let mut state = self.state.lock().await;
        state.silences.push(s.clone());
        self.persist(&state);
        Ok(s)
    }

    pub async fn delete_silence(&self, id: &str) -> bool {
        let mut state = self.state.lock().await;
        let before = state.silences.len();
        state.silences.retain(|s| s.id != id);
        let removed = state.silences.len() != before;
        if removed {
            self.persist(&state);
        }
        removed
    }
}

fn rand_u16() -> u16 {
    // Enough to keep two silences created in the same second from colliding
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0)
        % 65536) as u16
}

fn tr_resolved(lang: &str) -> &'static str {
    if lang == "es" { "Resuelta" } else { "Resolved" }
}

/// Evaluation loop: runs every `defaults.every`
pub async fn run(app: Arc<App>) {
    // Delivery runs in its own loop so a slow channel does not delay evaluation
    let a = app.clone();
    tokio::spawn(async move {
        loop {
            // Delivery builds Slack sparklines with the PromQL engine: a panic there must not end
            // the loop, which nothing would restart
            if let Err(p) = std::panic::AssertUnwindSafe(a.alerts.deliver(Some(&a.promql))).catch_unwind().await {
                tracing::error!("alerts: delivery panicked: {}", panic_message(&*p));
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    loop {
        if let Err(p) = std::panic::AssertUnwindSafe(app.alerts.tick(&app)).catch_unwind().await {
            tracing::error!("alerts: evaluation cycle panicked: {}", panic_message(&*p));
        }
        let every = crate::query::parse_duration(&app.alerts.config().await.defaults.every)
            .unwrap_or(30)
            .clamp(10, 3600);
        tokio::time::sleep(Duration::from_secs(every as u64)).await;
    }
}

pub struct Message {
    pub title: String,
    pub text: String,
    /// Worst severity among firing alerts (None if all are resolved)
    pub worst: Option<Severity>,
    pub alerts: Vec<Value>,
}

impl Message {
    /// `series`: the points of the firing alerts that have them (alert_series), which go with
    /// them as `series` and, when the rule compares against a number, `threshold`
    pub fn build(cfg: &Config, trs: &[&Transition], lang: &str, series: &HashMap<String, Vec<(i64, f64)>>) -> Message {
        let base = std::env::var("ATALAYA_PUBLIC_URL").ok().filter(|b| !b.is_empty());
        let mut firing = Vec::new();
        let mut resolved = Vec::new();
        let mut alerts = Vec::new();
        for tr in trs {
            let Some(rule) = cfg.rules.iter().find(|r| r.id == tr.rule) else { continue };
            let who = labels_text(&tr.labels);
            let line = format!("{}{}", rule.title.get(lang), if who.is_empty() { String::new() } else { format!(" ({who})") });
            let mut alert = json!({ "rule": rule.id, "title": rule.title.get(lang), "severity": rule.severity, "state": tr.to, "labels": tr.labels,
                                "value": tr.value, "summary": rule.render_summary(lang, &tr.labels, tr.value), "ts": tr.ts,
                                "since": tr.since, "runbook": rule.runbook.as_ref().map(|r| r.get(lang)),
                                "links": alert_links(base.as_deref(), rule, &tr.labels) });
            // JSON has no NaN or infinity: those points are left out
            if tr.to == "firing"
                && let Some(pts) = series.get(&instance_key(&tr.rule, &tr.labels))
            {
                let pts: Vec<(i64, f64)> = pts.iter().copied().filter(|p| p.1.is_finite()).collect();
                if pts.len() >= 2 {
                    alert["series"] = json!(pts);
                    if let Some((op, v)) = spark_threshold(&rule.expr).filter(|t| t.1.is_finite()) {
                        alert["threshold"] = json!({ "op": op, "value": v });
                    }
                }
            }
            alerts.push(alert);
            if tr.to == "firing" {
                firing.push((
                    rule.severity,
                    format!("{} {line}\n   {}", sev_icon(rule.severity), rule.render_summary(lang, &tr.labels, tr.value)),
                ));
            } else {
                resolved.push(format!("✅ {line}"));
            }
        }
        firing.sort_by_key(|f| std::cmp::Reverse(f.0));
        let worst = firing.first().map(|f| f.0);
        let n_f = firing.len();
        let n_r = resolved.len();
        let title = match (n_f, n_r) {
            (0, _) => format!("atalaya · {n_r} resolved"),
            (_, 0) => format!("atalaya · {n_f} {} firing", worst.map(sev_name).unwrap_or("")),
            _ => format!("atalaya · {n_f} firing, {n_r} resolved"),
        };
        let mut text = firing.into_iter().map(|f| f.1).chain(resolved).collect::<Vec<_>>().join("\n");
        if let Ok(base) = std::env::var("ATALAYA_PUBLIC_URL")
            && !base.is_empty()
        {
            text.push_str(&format!("\n{}/#/alerts", base.trim_end_matches('/')));
        }
        Message { title, text, worst, alerts }
    }
}

/// Where to look at an alert, for the webhook: the alerts page, the rule's dashboard and the logs
/// of its service (the `job` label). Empty without ATALAYA_PUBLIC_URL
fn alert_links(base: Option<&str>, rule: &Rule, labels: &Labels) -> Value {
    let Some(b) = base.map(|b| b.trim_end_matches('/')) else { return json!({}) };
    let mut links = serde_json::Map::new();
    links.insert("alerts".into(), json!(format!("{b}/#/alerts")));
    if let Some(d) = &rule.dashboard {
        links.insert("dashboard".into(), json!(format!("{b}/#/dashboards/{d}")));
    }
    if let Some(svc) = labels.get("job") {
        links.insert("logs".into(), json!(format!("{b}/#/logs?q={}", url_encode(&format!("service:{svc}")))));
    }
    Value::Object(links)
}

fn sev_icon(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "🔴",
        Severity::Warning => "🟠",
        Severity::Info => "🔵",
    }
}
fn sev_name(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "critical",
        Severity::Warning => "warning",
        Severity::Info => "info",
    }
}

fn env_required(name: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Ok(v),
        _ => bail!("missing environment variable {name}"),
    }
}

async fn send(http: &reqwest::Client, ch: &Channel, msg: &Message) -> Result<()> {
    match ch {
        Channel::Log => {
            tracing::warn!(target: "alerts", "{}\n{}", msg.title, msg.text);
            Ok(())
        }
        Channel::Ntfy { url_env, token_env } => {
            let url = env_required(url_env)?;
            let (base, topic) = url.trim_end_matches('/').rsplit_once('/').context("the ntfy URL must end with the topic")?;
            let priority = match msg.worst {
                Some(Severity::Critical) => 5,
                Some(Severity::Warning) => 4,
                Some(Severity::Info) => 3,
                None => 2,
            };
            let tags = match msg.worst {
                Some(Severity::Critical) => "rotating_light",
                Some(Severity::Warning) => "warning",
                Some(Severity::Info) => "information_source",
                None => "white_check_mark",
            };
            let mut req = http
                .post(base)
                .json(&json!({ "topic": topic, "title": msg.title, "message": msg.text, "priority": priority, "tags": [tags] }));
            if let Some(t) = token_env
                && let Ok(tok) = std::env::var(t)
                && !tok.is_empty()
            {
                req = req.bearer_auth(tok);
            }
            check(req.send().await.map_err(reqwest::Error::without_url)?).await
        }
        Channel::Telegram { bot_token_env, chat_id_env } => {
            let token = env_required(bot_token_env)?;
            let chat = env_required(chat_id_env)?;
            let req = http
                .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
                .json(&json!({ "chat_id": chat, "text": format!("{}\n{}", msg.title, msg.text), "disable_web_page_preview": true }));
            check(req.send().await.map_err(reqwest::Error::without_url)?).await
        }
        Channel::Webhook { url_env } => {
            let url = env_required(url_env)?;
            let status = match (msg.worst.is_some(), msg.alerts.iter().any(|a| a["state"] == "resolved")) {
                (true, false) => "firing",
                (false, true) => "resolved",
                _ => "mixed",
            };
            let req = http
                .post(url)
                .json(&json!({ "status": status, "title": msg.title, "text": msg.text, "alerts": msg.alerts }));
            check(req.send().await.map_err(reqwest::Error::without_url)?).await
        }
        // deliver() sends Slack its cards (slack_cards); this is only the batch as one card
        Channel::Slack { url_env } => {
            let color = match msg.worst {
                Some(s) => sev_color(s),
                None => RESOLVED_COLOR,
            };
            let card = slack_card(
                &msg.title,
                &msg.title,
                color,
                vec![json!({ "type": "section", "text": { "type": "mrkdwn", "text": slack_esc(&msg.text) } })],
            );
            let out = send_slack(http, &env_required(url_env)?, &[&card]).await;
            match (out.error, out.rejected.into_iter().next()) {
                (Some(e), _) => Err(e),
                (None, Some(r)) => Err(anyhow::anyhow!("Slack rejected the card: {r}")),
                (None, None) => Ok(()),
            }
        }
    }
}

/// Most cards in one batch: the rest go in a last line that links to the alerts page
const SLACK_MAX_CARDS: usize = 10;
const SPARK_POINTS: usize = 24;
/// What a sparkline covers before the alert fired, and its step
const SPARK_RANGE: i64 = 3600;
const SPARK_STEP: i64 = 150;
/// A webhook's series cover the same hour with a point a minute, enough to draw it
const SERIES_STEP: i64 = 60;
const RESOLVED_COLOR: &str = "#2eb67d";
const FLAP_COLOR: &str = "#a0a0a0";

fn sev_color(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "#e01e5a",
        Severity::Warning => "#ecb22e",
        Severity::Info => "#36c5f0",
    }
}

/// Slack's mrkdwn reads `&`, `<` and `>` as markup
fn slack_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// One Slack message: the title once, above an attachment whose bar takes `color`. `text` only
/// goes to the notification (with blocks, Slack does not show it in the channel)
fn slack_card(text: &str, title: &str, color: &str, blocks: Vec<Value>) -> Value {
    json!({
        "text": text,
        "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": format!("*{}*", slack_esc(title)) } }],
        "attachments": [{ "color": color, "blocks": blocks }],
    })
}

/// A time in Slack's own format, which each reader sees in their time zone (`ago` relative to when
/// they read it); the fallback, for clients that do not render it, is UTC
fn slack_time(ts: i64, with_ago: bool) -> String {
    let utc = chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%H:%M UTC").to_string())
        .unwrap_or_default();
    let fmt = if with_ago { "{time} · {ago}" } else { "{time}" };
    format!("<!date^{ts}^{fmt}|{utc}>")
}

fn human_duration(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86400 => match (s / 3600, s % 3600 / 60) {
            (h, 0) => format!("{h} h"),
            (h, m) => format!("{h} h {m} min"),
        },
        _ => match (s / 86400, s % 86400 / 3600) {
            (d, 0) => format!("{d} d"),
            (d, h) => format!("{d} d {h} h"),
        },
    }
}

/// A text sparkline (▁ to █) of up to SPARK_POINTS values, scaled to their own range. None with
/// fewer than two values
fn sparkline(values: &[f64]) -> Option<String> {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let v: Vec<f64> = values.iter().copied().filter(|x| x.is_finite()).collect();
    if v.len() < 2 {
        return None;
    }
    let n = v.len().min(SPARK_POINTS);
    let pts: Vec<f64> = (0..n).map(|i| v[i * (v.len() - 1) / (n - 1)]).collect();
    let (lo, hi) = pts.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &x| (a.min(x), b.max(x)));
    Some(
        pts.iter()
            .map(|&x| {
                if hi > lo {
                    BARS[((x - lo) / (hi - lo) * 7.0).round() as usize]
                } else {
                    BARS[3]
                }
            })
            .collect(),
    )
}

/// What a sparkline draws for a rule: its expression without the threshold comparison
/// (`disk_used > 85` → `disk_used`), so the series keeps its values below the threshold too.
/// Anything else is drawn as it is
fn spark_expr(expr: &str) -> Option<String> {
    use promql_parser::parser::{self, Expr};
    let mut e = parser::parse(expr).ok()?;
    while let Expr::Paren(p) = e {
        e = *p.expr;
    }
    Some(match e {
        Expr::Binary(b) if b.op.is_comparison_operator() => match (b.lhs.as_ref(), b.rhs.as_ref()) {
            (Expr::NumberLiteral(_), other) => other.to_string(),
            (other, _) => other.to_string(),
        },
        other => other.to_string(),
    })
}

/// The threshold a rule compares its series against, as the series sees it: `disk_used > 85` is
/// `(">", 85)` and so is `85 < disk_used`. None when the comparison is not against a number
fn spark_threshold(expr: &str) -> Option<(&'static str, f64)> {
    use promql_parser::parser::{self, Expr};
    let mut e = parser::parse(expr).ok()?;
    while let Expr::Paren(p) = e {
        e = *p.expr;
    }
    let Expr::Binary(b) = e else { return None };
    if !b.op.is_comparison_operator() {
        return None;
    }
    let op = |flip: bool| -> Option<&'static str> {
        Some(match (b.op.to_string().as_str(), flip) {
            (">", false) | ("<", true) => ">",
            ("<", false) | (">", true) => "<",
            (">=", false) | ("<=", true) => ">=",
            ("<=", false) | (">=", true) => "<=",
            ("==", _) => "==",
            ("!=", _) => "!=",
            _ => return None,
        })
    };
    match (b.lhs.as_ref(), b.rhs.as_ref()) {
        (_, Expr::NumberLiteral(n)) => Some((op(false)?, n.val)),
        (Expr::NumberLiteral(n), _) => Some((op(true)?, n.val)),
        _ => None,
    }
}

/// The points behind each firing alert's sparkline or chart: spark_expr over the hour before it
/// fired, one per `step`, for the series with its labels. At most SLACK_MAX_CARDS queries per
/// batch; one that fails leaves that alert without them
async fn alert_series(engine: &atalaya::promql::Backend, cfg: &Config, trs: &[&Transition], step: i64) -> HashMap<String, Vec<(i64, f64)>> {
    let mut out = HashMap::new();
    for tr in trs.iter().filter(|t| t.to == "firing").take(SLACK_MAX_CARDS) {
        let Some(rule) = cfg.rules.iter().find(|r| r.id == tr.rule && r.kind == Kind::Metric) else {
            continue;
        };
        let Some(expr) = spark_expr(&rule.expr) else { continue };
        let Ok(r) = engine.range_for_alerts(&expr, tr.ts - SPARK_RANGE, tr.ts, step).await else {
            continue;
        };
        if let Output::Matrix(m) = r.output
            && let Some((_, pts)) = m.into_iter().find(|(l, _)| tr.labels.iter().all(|(k, v)| l.get(k) == Some(v)))
        {
            out.insert(instance_key(&tr.rule, &tr.labels), pts);
        }
    }
    out
}

/// The values behind each firing alert's Slack sparkline
async fn slack_sparks(engine: &atalaya::promql::Backend, cfg: &Config, trs: &[&Transition]) -> HashMap<String, Vec<f64>> {
    alert_series(engine, cfg, trs, SPARK_STEP)
        .await
        .into_iter()
        .map(|(k, pts)| (k, pts.into_iter().map(|p| p.1).collect()))
        .collect()
}

fn label_title(k: &str) -> &str {
    match k {
        "instance" => "Host",
        "job" => "Service",
        "mountpoint" => "Mount point",
        _ => k,
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The links of a card: the alerts page, the rule's dashboard, the logs of its service (the `job`
/// label), its runbook, and the rule id
fn slack_links(base: Option<&str>, rule: &Rule, labels: &Labels, lang: &str) -> String {
    let mut parts = Vec::new();
    if let Some(b) = base.map(|b| b.trim_end_matches('/')) {
        parts.push(format!("<{b}/#/alerts|View alert>"));
        if let Some(d) = &rule.dashboard {
            parts.push(format!("<{b}/#/dashboards/{d}|Dashboard>"));
        }
        if let Some(svc) = labels.get("job") {
            parts.push(format!("<{b}/#/logs?q={}|Logs of {}>", url_encode(&format!("service:{svc}")), slack_esc(svc)));
        }
    }
    if let Some(rb) = rule.runbook.as_ref().map(|r| r.get(lang))
        && (rb.starts_with("https://") || rb.starts_with("http://"))
    {
        parts.push(format!("<{rb}|Runbook>"));
    }
    parts.push(format!("rule `{}`", slack_esc(&rule.id)));
    parts.join("  ·  ")
}

/// An alert's labels in one line: `host-1 · /data` (empty for an alert without labels: a logs rule,
/// `sum(…) > 0`)
fn labels_line(labels: &Labels) -> String {
    labels.values().map(|v| format!("`{}`", slack_esc(v))).collect::<Vec<_>>().join(" · ")
}

/// A section with this text, or none: Slack rejects the whole message (400 invalid_blocks) when a
/// section's text is empty
fn text_section(text: String) -> Option<Value> {
    (!text.trim().is_empty()).then(|| json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } }))
}

fn firing_card(rule: &Rule, tr: &Transition, spark: Option<&[f64]>, base: Option<&str>, lang: &str) -> Value {
    let summary = rule.render_summary(lang, &tr.labels, tr.value);
    let title = format!(
        "{} {} · {}",
        sev_icon(rule.severity),
        sev_name(rule.severity).to_uppercase(),
        rule.title.get(lang)
    );
    // Up to 8 labels: a section takes 10 fields, and Since and Value are two
    let mut fields: Vec<Value> = tr
        .labels
        .iter()
        .take(8)
        .map(|(k, v)| {
            let v: String = v.chars().take(200).collect();
            json!({ "type": "mrkdwn", "text": format!("*{}*\n{}", slack_esc(label_title(k)), slack_esc(&v)) })
        })
        .collect();
    fields.push(json!({ "type": "mrkdwn", "text": format!("*Since*\n{}", slack_time(tr.since.unwrap_or(tr.ts), true)) }));
    fields.push(json!({ "type": "mrkdwn", "text": format!("*Value*\n`{}`", fmt_value(tr.value)) }));
    let mut blocks: Vec<Value> = text_section(slack_esc(&summary)).into_iter().collect();
    blocks.push(json!({ "type": "section", "fields": fields }));
    if let Some(v) = spark
        && let Some(line) = sparkline(v)
    {
        let first = v.iter().copied().find(|x| x.is_finite()).unwrap_or(f64::NAN);
        let last = v.iter().copied().rev().find(|x| x.is_finite()).unwrap_or(f64::NAN);
        blocks.push(json!({ "type": "section", "text": { "type": "mrkdwn",
            "text": format!("*Last hour*   `{line}`   {} → {}", fmt_value(first), fmt_value(last)) } }));
    }
    blocks.push(json!({ "type": "context", "elements": [{ "type": "mrkdwn", "text": slack_links(base, rule, &tr.labels, lang) }] }));
    slack_card(&format!("{title} — {summary}"), &title, sev_color(rule.severity), blocks)
}

fn resolved_card(rule: &Rule, tr: &Transition, base: Option<&str>, lang: &str) -> Value {
    let lasted = tr.since.map(|s| format!(" — after {}", human_duration(tr.ts - s))).unwrap_or_default();
    let title = format!("✅ RESOLVED · {}{lasted}", rule.title.get(lang));
    let fired = tr.since.map(|s| format!("Fired {} · ", slack_time(s, false))).unwrap_or_default();
    let mut blocks: Vec<Value> = text_section(labels_line(&tr.labels)).into_iter().collect();
    blocks.push(json!({ "type": "context", "elements": [{ "type": "mrkdwn",
        "text": format!("{fired}resolved {} · last value `{}`  ·  {}", slack_time(tr.ts, false), fmt_value(tr.value), slack_links(base, rule, &tr.labels, lang)) }] }));
    slack_card(&title, &title, RESOLVED_COLOR, blocks)
}

/// Fired and resolved within the same batch: one line instead of two cards
fn flap_card(rule: &Rule, fired: &Transition, resolved: &Transition, base: Option<&str>, lang: &str) -> Value {
    let title = format!("⚡ FLAPPING · {}", rule.title.get(lang));
    let start = fired.since.unwrap_or(fired.ts);
    let when = format!(
        "{} → {} ({})",
        slack_time(start, false),
        slack_time(resolved.ts, false),
        human_duration(resolved.ts - start)
    );
    let labels = labels_line(&resolved.labels);
    let blocks = vec![
        json!({ "type": "section", "text": { "type": "mrkdwn", "text": if labels.is_empty() { when } else { format!("{labels} · {when}") } } }),
        json!({ "type": "context", "elements": [{ "type": "mrkdwn",
            "text": format!("Fired and resolved within the same batch  ·  {}", slack_links(base, rule, &resolved.labels, lang)) }] }),
    ];
    slack_card(&title, &title, FLAP_COLOR, blocks)
}

/// The Slack messages for a batch of transitions: one card per alert, firing ones first (worst
/// severity first), then flapping ones (fired and resolved in this batch), then resolved ones.
/// Past SLACK_MAX_CARDS, the rest go in a last line
#[cfg(test)]
fn slack_cards(cfg: &Config, trs: &[&Transition], sparks: &HashMap<String, Vec<f64>>, base: Option<&str>) -> Vec<Value> {
    slack_cards_for(cfg, trs, sparks, base).into_iter().map(|c| c.0).collect()
}

/// slack_cards, each card with the positions in `trs` of the transitions it carries (so delivery
/// knows which notifications a card that went through settles)
fn slack_cards_for(cfg: &Config, trs: &[&Transition], sparks: &HashMap<String, Vec<f64>>, base: Option<&str>) -> Vec<(Value, Vec<usize>)> {
    // Each alert's transitions in this batch, in order
    let mut by: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, tr) in trs.iter().enumerate() {
        let key = instance_key(&tr.rule, &tr.labels);
        match by.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(i),
            None => by.push((key, vec![i])),
        }
    }
    let (mut firing, mut flaps, mut resolved) = (Vec::new(), Vec::new(), Vec::new());
    for (key, idx) in by {
        let ts: Vec<&Transition> = idx.iter().map(|&i| trs[i]).collect();
        let (Some(first), Some(last)) = (ts.first(), ts.last()) else { continue };
        let Some(rule) = cfg.rules.iter().find(|r| r.id == first.rule) else {
            continue;
        };
        if last.to == "firing" {
            firing.push((
                rule.severity,
                (firing_card(rule, last, sparks.get(&key).map(|v| v.as_slice()), base, &cfg.defaults.lang), idx),
            ));
        } else if let Some(fired) = ts.iter().find(|t| t.to == "firing") {
            flaps.push((flap_card(rule, fired, last, base, &cfg.defaults.lang), idx));
        } else {
            resolved.push((resolved_card(rule, last, base, &cfg.defaults.lang), idx));
        }
    }
    firing.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut cards: Vec<(Value, Vec<usize>)> = firing.into_iter().map(|f| f.1).chain(flaps).chain(resolved).collect();
    if cards.len() > SLACK_MAX_CARDS {
        let rest = cards.len() - (SLACK_MAX_CARDS - 1);
        let rest_idx: Vec<usize> = cards.drain(SLACK_MAX_CARDS - 1..).flat_map(|c| c.1).collect();
        let link = base
            .map(|b| format!("  ·  <{}/#/alerts|View all in Atalaya>", b.trim_end_matches('/')))
            .unwrap_or_default();
        cards.push((
            json!({
                "text": format!("…and {rest} more alert changes"),
                "blocks": [{ "type": "context", "elements": [{ "type": "mrkdwn", "text": format!("…and *{rest}* more alert changes in this batch{link}") }] }],
            }),
            rest_idx,
        ));
    }
    cards
}

struct SlackOutcome {
    /// How many of the cards, from the first, are settled: posted, or rejected for good
    done: usize,
    /// Why the card at `done` did not go through, if it did not (a timeout, a 5xx, a 429, a
    /// revoked webhook…): it and the ones after it are retried
    error: Option<anyhow::Error>,
    /// Cards Slack rejected for their content (400: invalid_blocks, invalid_payload…). The same
    /// card is rejected on every retry, so it is not retried
    rejected: Vec<String>,
}

/// Posts the cards in order. A webhook takes about one message a second, so they go a second
/// apart. Stops at the first failure worth retrying, so the cards before it are not posted again
async fn send_slack(http: &reqwest::Client, url: &str, cards: &[&Value]) -> SlackOutcome {
    let mut out = SlackOutcome {
        done: 0,
        error: None,
        rejected: Vec::new(),
    };
    for (i, card) in cards.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let sent = match http.post(url).json(card).send().await {
            Ok(resp) => check(resp).await,
            Err(e) => Err(anyhow::Error::from(e.without_url())),
        };
        match sent {
            Ok(()) => {}
            Err(e) if e.downcast_ref::<HttpError>().is_some_and(|h| h.status == 400) => {
                let text = card["text"].as_str().unwrap_or_default().chars().take(120).collect::<String>();
                out.rejected.push(format!("{e:#} (card: {text})"));
            }
            Err(e) => {
                out.error = Some(e);
                return out;
            }
        }
        out.done = i + 1;
    }
    out
}

/// Error with the status code and the start of the body, without the URL (it may contain the token).
/// Errors from `send` drop it too (`without_url`): a timeout would print it
async fn check(resp: reqwest::Response) -> Result<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    Err(HttpError {
        status: status.as_u16(),
        body: body.chars().take(200).collect(),
    }
    .into())
}

#[derive(Debug)]
struct HttpError {
    status: u16,
    body: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "response {}: {}", self.status, self.body)
    }
}

impl std::error::Error for HttpError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn pending_then_firing_then_resolved() {
        let mut inst = BTreeMap::new();
        let m = vec![(labels(&[("instance", "host-1")]), 0.0)];
        // First time: pending, no transition
        assert!(step(&mut inst, "down", &m, 1000, 180).is_empty());
        assert_eq!(inst.len(), 1);
        assert_eq!(inst.values().next().unwrap().phase, Phase::Pending);
        // `for` has not elapsed yet
        assert!(step(&mut inst, "down", &m, 1100, 180).is_empty());
        // `for` elapsed: firing
        let tr = step(&mut inst, "down", &m, 1180, 180);
        assert_eq!(tr.len(), 1);
        assert_eq!((tr[0].from.as_str(), tr[0].to.as_str()), ("pending", "firing"));
        assert_eq!(inst.values().next().unwrap().since, 1180);
        // Condition clears: resolved and removed
        let tr = step(&mut inst, "down", &[], 1300, 180);
        assert_eq!(tr.len(), 1);
        assert_eq!(tr[0].to, "resolved");
        assert!(inst.is_empty());
    }

    #[test]
    fn pending_that_clears_is_silent() {
        let mut inst = BTreeMap::new();
        let m = vec![(labels(&[("instance", "host-2")]), 1.0)];
        step(&mut inst, "r", &m, 10, 300);
        assert!(step(&mut inst, "r", &[], 20, 300).is_empty());
        assert!(inst.is_empty());
    }

    #[test]
    fn for_zero_fires_at_once_and_rules_do_not_mix() {
        let mut inst = BTreeMap::new();
        let tr = step(&mut inst, "ups", &[(labels(&[]), 1.0)], 5, 0);
        assert_eq!(tr.len(), 1);
        assert_eq!(tr[0].from, "inactive");
        // Another rule with no matches does not resolve the UPS one
        assert!(step(&mut inst, "other", &[], 6, 0).is_empty());
        assert_eq!(inst.len(), 1);
    }

    #[test]
    fn silence_matching() {
        let s = Silence {
            id: "s".into(),
            rule: Some("disk".into()),
            labels: labels(&[("instance", "host-1")]),
            until: 100,
            comment: String::new(),
            created: 0,
        };
        assert!(s.matches("disk", &labels(&[("instance", "host-1"), ("mountpoint", "/")]), 50));
        assert!(!s.matches("disk", &labels(&[("instance", "host-2")]), 50));
        assert!(!s.matches("mem", &labels(&[("instance", "host-1")]), 50));
        assert!(!s.matches("disk", &labels(&[("instance", "host-1")]), 100));
        let all = Silence {
            id: "a".into(),
            rule: None,
            labels: Labels::new(),
            until: 100,
            comment: String::new(),
            created: 0,
        };
        assert!(all.matches("anything", &labels(&[("x", "y")]), 1));
    }

    #[test]
    fn a_rule_without_summary_loads_and_shows_its_value() {
        // The logs example in docs/alerts.md has no summary
        let cfg: Config = serde_saphyr::from_str(
            "rules:\n  - id: app-errors\n    title: Errors in my-app\n    kind: logs\n    filters: ['service:my-app']\n    threshold: 20\n",
        )
        .unwrap();
        assert_eq!(cfg.rules[0].render_summary("en", &labels(&[]), 23.0), "23");
    }

    #[test]
    fn summary_rendering_and_values() {
        let l = labels(&[("instance", "host-1"), ("mountpoint", "/data")]);
        assert_eq!(render("{{instance}} {{mountpoint}} at {{value}} %", &l, 91.456), "host-1 /data at 91.46 %");
        assert_eq!(fmt_value(3.0), "3");
        assert_eq!(fmt_value(1234.5), "1234");
        assert_eq!(fmt_value(0.5), "0.5");
    }

    #[test]
    fn yaml_parses_and_validates() {
        let y = r#"
defaults: { every: 30s, for: 5m, notify: [default] }
channels:
  default: { type: log }
  n: { type: ntfy, url_env: NTFY_URL, token_env: NTFY_TOKEN }
rules:
  - id: target-down
    title: { en: Target down, es: Objetivo caído }
    severity: critical
    expr: up == 0
    for: 3m
    summary: { en: "{{job}} on {{instance}} is down", es: "{{job}} en {{instance}} no responde" }
  - id: ch-errors
    title: ClickHouse errors
    kind: logs
    filters: ["service:clickhouse", "level:ERROR"]
    window: 10m
    threshold: 200
    for: 0s
    summary: "{{value}} errors in 10 min"
"#;
        let cfg: Config = serde_saphyr::from_str(y).unwrap();
        validate(&cfg).unwrap();
        assert_eq!(cfg.rules[0].for_secs(&cfg.defaults), 180);
        assert_eq!(cfg.rules[1].for_secs(&cfg.defaults), 0);
        assert_eq!(cfg.rules[1].window_secs(), 600);
        assert_eq!(cfg.channels["n"].env_vars(), vec!["NTFY_URL", "NTFY_TOKEN"]);
        assert_eq!(cfg.rules[0].title.get("es"), "Objetivo caído");
        // Unknown channel
        let bad = r#"
channels: { default: { type: log } }
rules:
  - { id: x, title: X, expr: up, summary: s, notify: [nope] }
"#;
        assert!(validate(&serde_saphyr::from_str(bad).unwrap()).is_err());
        // Logs rule without threshold
        let bad = r#"
channels: { default: { type: log } }
rules:
  - { id: x, title: X, kind: logs, filters: ["level:ERROR"], summary: s }
"#;
        assert!(validate(&serde_saphyr::from_str(bad).unwrap()).is_err());
    }

    #[test]
    fn message_groups_firing_first() {
        let cfg: Config = serde_saphyr::from_str(
            r#"
channels: { default: { type: log } }
rules:
  - { id: a, title: Disk full, severity: warning, expr: x, summary: "{{mountpoint}} at {{value}} %" }
  - { id: b, title: UPS on battery, severity: critical, expr: y, summary: "Running on battery" }
"#,
        )
        .unwrap();
        let t1 = Transition {
            ts: 1,
            rule: "a".into(),
            labels: labels(&[("instance", "host-1"), ("mountpoint", "/")]),
            from: "pending".into(),
            to: "firing".into(),
            value: 91.0,
            since: None,
        };
        let t2 = Transition {
            ts: 2,
            rule: "b".into(),
            labels: Labels::new(),
            from: "inactive".into(),
            to: "firing".into(),
            value: 1.0,
            since: None,
        };
        let t3 = Transition {
            ts: 3,
            rule: "a".into(),
            labels: labels(&[("instance", "host-2"), ("mountpoint", "/")]),
            from: "firing".into(),
            to: "resolved".into(),
            value: 80.0,
            since: None,
        };
        let m = Message::build(&cfg, &[&t1, &t2, &t3], "en", &HashMap::new());
        assert_eq!(m.worst, Some(Severity::Critical));
        assert!(m.title.contains("2 firing, 1 resolved"));
        let first = m.text.lines().next().unwrap();
        assert!(first.contains("UPS on battery"), "{first}");
        assert!(m.text.contains("/ at 91 %"));
        assert!(m.text.contains("✅ Disk full (instance=host-2,mountpoint=/)"));
    }

    fn tr(rule: &str, ls: &[(&str, &str)], to: &str, ts: i64, since: Option<i64>, value: f64) -> Transition {
        Transition {
            ts,
            rule: rule.into(),
            labels: labels(ls),
            from: String::new(),
            to: to.into(),
            value,
            since,
        }
    }

    fn slack_cfg() -> Config {
        serde_saphyr::from_str(
            r#"
channels: { team: { type: slack, url_env: X } }
rules:
  - { id: target-down, title: Service not reporting, severity: warning, expr: 'up == 0', summary: "{{job}} on {{instance}} has not answered", dashboard: nomad }
  - { id: disk-full, title: Disk almost full, severity: critical, expr: 'disk > 85', summary: "{{mountpoint}} <at> {{value}} %" }
"#,
        )
        .unwrap()
    }

    /// A card per alert: firing ones first, the worst severity first; a firing card has its labels
    /// as fields, the time it fired as a Slack date, its value, the sparkline and the links; the
    /// title appears once (the top-level text only goes to the notification)
    /// defaults.lang picks the rules' texts; the webhook gets when each alert started, its runbook
    /// and where to look at it
    #[test]
    fn notifications_in_the_configured_language_with_since_runbook_and_links() {
        let cfg: Config = serde_saphyr::from_str(
            r#"
defaults: { lang: es }
channels: { default: { type: log } }
rules:
  - id: a
    title: { en: Disk full, es: Disco lleno }
    severity: warning
    expr: x
    summary: { en: "{{mountpoint}} at {{value}} %", es: "{{mountpoint}} al {{value}} %" }
    runbook: { en: "https://wiki.example/disk", es: "https://wiki.example/disco" }
    dashboard: nodes
  - { id: b, title: Only English, severity: info, expr: "y > 0.8", summary: "same" }
"#,
        )
        .unwrap();
        validate(&cfg).unwrap();
        let a = tr(
            "a",
            &[("instance", "host-1"), ("job", "node"), ("mountpoint", "/")],
            "resolved",
            2000,
            Some(800),
            80.0,
        );
        let b = tr("b", &[], "firing", 2000, Some(2000), 1.0);
        let mut series = HashMap::new();
        series.insert(instance_key("b", &b.labels), vec![(1940, 0.5), (1970, f64::NAN), (2000, 1.0)]);
        series.insert(instance_key("a", &a.labels), vec![(1940, 70.0), (2000, 80.0)]);
        let m = Message::build(&cfg, &[&a, &b], &cfg.defaults.lang, &series);
        assert_eq!(m.alerts[0]["title"], "Disco lleno");
        assert!(m.alerts[0].get("series").is_none(), "a resolved alert goes without its series");
        assert_eq!(m.alerts[1]["series"], json!([[1940, 0.5], [2000, 1.0]]), "without the points JSON cannot carry");
        assert_eq!(m.alerts[1]["threshold"], json!({ "op": ">", "value": 0.8 }));
        assert_eq!(m.alerts[0]["summary"], "/ al 80 %");
        assert_eq!(m.alerts[0]["runbook"], "https://wiki.example/disco");
        assert_eq!((m.alerts[0]["since"].as_i64(), m.alerts[0]["ts"].as_i64()), (Some(800), Some(2000)));
        assert_eq!(m.alerts[1]["title"], "Only English", "a text without the language falls back");
        assert!(m.alerts[1]["runbook"].is_null());
        assert!(m.text.contains("✅ Disco lleno"), "{}", m.text);

        let rule = &cfg.rules[0];
        assert_eq!(
            alert_links(Some("https://atalaya.example/"), rule, &a.labels),
            json!({ "alerts": "https://atalaya.example/#/alerts", "dashboard": "https://atalaya.example/#/dashboards/nodes",
                    "logs": "https://atalaya.example/#/logs?q=service%3Anode" })
        );
        assert_eq!(alert_links(None, rule, &a.labels), json!({}));

        let bad: Config = serde_saphyr::from_str("defaults: { lang: fr }\nchannels: { default: { type: log } }\nrules: []\n").unwrap();
        assert!(validate(&bad).is_err());
    }

    #[test]
    fn slack_cards_one_per_alert_with_fields_sparkline_and_links() {
        let cfg = slack_cfg();
        let w = tr("target-down", &[("instance", "gpu-20ch"), ("job", "vllm")], "firing", 1000, Some(1000), 0.0);
        let c = tr(
            "disk-full",
            &[("instance", "data-b"), ("mountpoint", "/data")],
            "firing",
            1010,
            Some(1010),
            96.0,
        );
        let mut sparks = HashMap::new();
        sparks.insert(instance_key("disk-full", &c.labels), vec![71.0, 80.0, 96.0]);
        let cards = slack_cards(&cfg, &[&w, &c], &sparks, Some("https://atalaya.example/"));
        assert_eq!(cards.len(), 2);
        let crit = &cards[0];
        assert_eq!(crit["blocks"][0]["text"]["text"], "*🔴 CRITICAL · Disk almost full*");
        assert_eq!(crit["attachments"][0]["color"], "#e01e5a");
        let body = crit["attachments"][0]["blocks"].to_string();
        assert!(body.contains("/data &lt;at&gt; 96 %"), "the summary is escaped: {body}");
        assert!(body.contains("*Host*\\ndata-b") && body.contains("*Mount point*\\n/data"), "{body}");
        assert!(body.contains("<!date^1010^{time} · {ago}|"), "{body}");
        assert!(body.contains("`▁▄█`   71 → 96"), "{body}");
        assert!(body.contains("<https://atalaya.example/#/alerts|View alert>"), "{body}");
        let warn = cards[1]["attachments"][0]["blocks"].to_string();
        assert!(warn.contains("<https://atalaya.example/#/dashboards/nomad|Dashboard>"), "{warn}");
        assert!(warn.contains("#/logs?q=service%3Avllm|Logs of vllm>"), "{warn}");
        assert!(!warn.contains("Last hour"), "no sparkline without its values: {warn}");
        assert!(
            !cards.iter().any(|c| c.to_string().contains("@here") || c.to_string().contains("<!here")),
            "no mentions"
        );
    }

    /// Fired and resolved in the same batch: one flapping card; resolved alone: how long it lasted
    #[test]
    fn slack_cards_flapping_and_resolved() {
        let cfg = slack_cfg();
        let l = [("instance", "gpu-20ch"), ("job", "vllm")];
        let f = tr("target-down", &l, "firing", 1000, Some(1000), 0.0);
        let r = tr("target-down", &l, "resolved", 1240, Some(1000), 0.0);
        let cards = slack_cards(&cfg, &[&f, &r], &HashMap::new(), None);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["blocks"][0]["text"]["text"], "*⚡ FLAPPING · Service not reporting*");
        assert!(cards[0].to_string().contains("(4 min)"), "{}", cards[0]);

        let r = tr(
            "disk-full",
            &[("instance", "data-b"), ("mountpoint", "/data")],
            "resolved",
            4300,
            Some(1000),
            62.0,
        );
        let cards = slack_cards(&cfg, &[&r], &HashMap::new(), None);
        assert_eq!(cards[0]["blocks"][0]["text"]["text"], "*✅ RESOLVED · Disk almost full — after 55 min*");
        assert_eq!(cards[0]["attachments"][0]["color"], "#2eb67d");
        assert!(cards[0].to_string().contains("last value `62`"), "{}", cards[0]);
    }

    #[test]
    fn slack_cards_are_capped() {
        let cfg = slack_cfg();
        let hosts: Vec<String> = (0..15).map(|i| format!("h{i}")).collect();
        let trs: Vec<Transition> = hosts
            .iter()
            .map(|h| tr("target-down", &[("instance", h), ("job", "x")], "firing", 1, Some(1), 0.0))
            .collect();
        let refs: Vec<&Transition> = trs.iter().collect();
        let cards = slack_cards(&cfg, &refs, &HashMap::new(), None);
        assert_eq!(cards.len(), SLACK_MAX_CARDS);
        assert!(
            cards.last().unwrap().to_string().contains("*6* more alert changes"),
            "{}",
            cards.last().unwrap()
        );
    }

    #[test]
    fn spark_expr_drops_the_threshold() {
        assert_eq!(spark_expr("disk > 85").unwrap(), "disk");
        assert_eq!(spark_expr("85 < disk").unwrap(), "disk");
        assert_eq!(spark_expr(r#"(up{job="x"} == 0)"#).unwrap(), r#"up{job="x"}"#);
        assert_eq!(spark_expr("100 * (1 - a / b) > 85").unwrap(), "100 * (1 - a / b)");
        assert_eq!(spark_expr("absent(up)").unwrap(), "absent(up)");
        assert!(spark_expr("not promql (").is_none());
    }

    #[test]
    fn spark_threshold_as_the_series_sees_it() {
        assert_eq!(spark_threshold("disk > 85"), Some((">", 85.0)));
        assert_eq!(spark_threshold("85 < disk"), Some((">", 85.0)));
        assert_eq!(spark_threshold("(free <= 0.1)"), Some(("<=", 0.1)));
        assert_eq!(spark_threshold(r#"up{job="x"} == 0"#), Some(("==", 0.0)));
        assert_eq!(spark_threshold("a > b"), None);
        assert_eq!(spark_threshold("absent(up)"), None);
        assert_eq!(spark_threshold("a + 1"), None);
    }

    #[test]
    fn sparkline_and_durations() {
        assert_eq!(sparkline(&[0.0, 7.0]).unwrap(), "▁█");
        assert_eq!(sparkline(&[3.0, 3.0, 3.0]).unwrap(), "▄▄▄");
        assert!(sparkline(&[1.0]).is_none());
        assert!(sparkline(&[f64::NAN, 1.0]).is_none());
        assert_eq!(sparkline(&(0..100).map(f64::from).collect::<Vec<_>>()).unwrap().chars().count(), SPARK_POINTS);
        assert_eq!(human_duration(45), "45 s");
        assert_eq!(human_duration(240), "4 min");
        assert_eq!(human_duration(3600 + 300), "1 h 5 min");
        assert_eq!(human_duration(2 * 86400), "2 d");
    }

    #[test]
    fn a_transition_without_since_loads() {
        let t: Transition = serde_json::from_str(r#"{"ts":1,"rule":"a","labels":{},"from":"pending","to":"firing","value":1}"#).unwrap();
        assert_eq!(t.since, None);
    }

    #[test]
    fn slack_channel_parses_and_needs_its_url() {
        let ch: Channel = serde_saphyr::from_str("{ type: slack, url_env: ATALAYA_TEST_SLACK_URL_UNSET }").unwrap();
        assert_eq!(ch.kind(), "slack");
        assert_eq!(ch.env_vars(), vec!["ATALAYA_TEST_SLACK_URL_UNSET"]);
        assert!(!ch.configured());
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atalaya-alerts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn compose_example_alerts_are_valid() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../examples/data/alerts.yaml"));
        let cfg = load_config(path).unwrap();
        assert!(cfg.rules.len() >= 10);
    }

    #[test]
    fn instance_keys_are_unambiguous() {
        let a = labels(&[("a", "x,b=y")]);
        let b = labels(&[("a", "x"), ("b", "y")]);
        assert_eq!(labels_text(&a), labels_text(&b), "the human-readable text does collide");
        assert_ne!(instance_key("r", &a), instance_key("r", &b));
    }

    #[tokio::test]
    async fn old_state_keys_are_migrated_on_load() {
        let dir = temp_dir("migrate");
        std::fs::create_dir_all(dir.join("alerts")).unwrap();
        let inst = Instance {
            rule: "r".into(),
            labels: labels(&[("instance", "host-1")]),
            phase: Phase::Firing,
            since: 1,
            value: 1.0,
            last_seen: 1,
        };
        let old = State {
            instances: [("r|instance=host-1".to_owned(), inst.clone())].into(),
            ..Default::default()
        };
        std::fs::write(dir.join("alerts/state.json"), serde_json::to_vec(&old).unwrap()).unwrap();
        let a = Alerts::new(dir.join("alerts.yaml"), &dir);
        let st = a.state.lock().await;
        assert!(st.instances.contains_key(&instance_key("r", &inst.labels)));
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn silences_changed_during_evaluation_survive() {
        let dir = temp_dir("silences");
        let a = Alerts::new(dir.join("alerts.yaml"), &dir);
        let old = a
            .add_silence(None, labels(&[("instance", "host-1")]), now() + 3600, "old".into())
            .await
            .unwrap();
        // The cycle copies the state and evaluates…
        let copy = a.state.lock().await.clone();
        // …while the API creates one silence and deletes another
        let new = a
            .add_silence(None, labels(&[("instance", "host-2")]), now() + 3600, "new".into())
            .await
            .unwrap();
        assert!(a.delete_silence(&old.id).await);
        a.finish_cycle(&Config::default(), copy, vec![], now()).await;
        let ids: Vec<String> = a.silences().await.into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![new.id.clone()]);
        // And that is what gets persisted
        let b = Alerts::new(dir.join("alerts.yaml"), &dir);
        assert_eq!(b.silences().await.into_iter().map(|s| s.id).collect::<Vec<_>>(), vec![new.id]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn undelivered_notifications_stay_queued_across_restarts() {
        let dir = temp_dir("outbox");
        std::fs::create_dir_all(&dir).unwrap();
        let yaml = dir.join("alerts.yaml");
        std::fs::write(
            &yaml,
            r#"
defaults: { group_wait: 0s, notify: [hook] }
channels: { hook: { type: webhook, url_env: ATALAYA_TEST_HOOK_NOT_SET } }
rules:
  - { id: a, title: Disk full, severity: warning, expr: x, summary: "full" }
"#,
        )
        .unwrap();
        let a = Alerts::new(yaml.clone(), &dir);
        let cfg = a.config().await;
        let tr = Transition {
            ts: 1,
            rule: "a".into(),
            labels: labels(&[("instance", "host-1")]),
            from: "pending".into(),
            to: "firing".into(),
            value: 1.0,
            since: None,
        };
        let copy = a.state.lock().await.clone();
        a.finish_cycle(&cfg, copy, vec![tr], now()).await;
        assert_eq!(a.pending().await, 1);
        a.deliver(None).await; // fails: the webhook variable is not set
        {
            let q = a.queue.lock().await;
            assert_eq!(q.len(), 1);
            assert_eq!(q[0].attempts, 1);
            assert!(q[0].next_try > now());
        }
        let b = Alerts::new(yaml, &dir);
        assert_eq!(b.pending().await, 1, "the outbox is restored on startup");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn firing(rule: &str, ls: &[(&str, &str)], value: f64) -> Instance {
        Instance {
            rule: rule.into(),
            labels: labels(ls),
            phase: Phase::Firing,
            since: 1,
            value,
            last_seen: 1,
        }
    }

    /// The App the evaluation loop gets, with a ClickHouse that nobody answers
    fn test_app(yaml: &Path, data: &Path) -> App {
        let ch = atalaya::ch::ClickHouse::new("http://127.0.0.1:1/".into(), "u".into(), String::new());
        App {
            promql: atalaya::promql::Backend::Native(Box::new(atalaya::promql::Engine::new(atalaya::promql::store::Store::new(
                ch.clone(),
                "atalaya".into(),
            )))),
            vlogs: None,
            ch,
            db: "atalaya".into(),
            dashboards: data.join("dashboards"),
            overview: data.join("overview.yaml"),
            timeline: data.join("timeline.yaml"),
            data: data.to_owned(),
            alerts: Alerts::new(yaml.to_owned(), data),
            overview_cache: Default::default(),
        }
    }

    #[tokio::test]
    async fn non_finite_values_survive_a_restart() {
        let dir = temp_dir("inf");
        let a = Alerts::new(dir.join("alerts.yaml"), &dir);
        let silence = a.add_silence(Some("x".into()), Labels::new(), now() + 3600, "keep me".into()).await.unwrap();
        let mut st = a.state.lock().await.clone();
        for (rule, v) in [("inf", f64::INFINITY), ("neg", f64::NEG_INFINITY), ("nan", f64::NAN), ("one", 1.5)] {
            let i = firing(rule, &[], v);
            st.instances.insert(instance_key(rule, &i.labels), i);
        }
        let tr = Transition {
            ts: now(),
            rule: "inf".into(),
            labels: Labels::new(),
            from: "inactive".into(),
            to: "firing".into(),
            value: f64::INFINITY,
            since: Some(now()),
        };
        a.append_history(std::slice::from_ref(&tr));
        a.finish_cycle(&Config::default(), st, vec![], now()).await;

        let b = Alerts::new(dir.join("alerts.yaml"), &dir);
        let st = b.state.lock().await;
        let value = |r: &str| st.instances[&instance_key(r, &Labels::new())].value;
        assert_eq!(value("inf"), f64::INFINITY);
        assert_eq!(value("neg"), f64::NEG_INFINITY);
        assert!(value("nan").is_nan());
        assert_eq!(value("one"), 1.5);
        assert_eq!(st.silences.iter().map(|s| &s.id).collect::<Vec<_>>(), vec![&silence.id]);
        drop(st);
        let h = b.history(0, i64::MAX);
        assert_eq!(h.len(), 1, "the transition is in the history");
        assert_eq!(h[0].value, f64::INFINITY);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_null_value_from_an_older_file_loads() {
        let i: Instance = serde_json::from_str(r#"{"rule":"r","labels":{},"phase":"firing","since":1,"value":null,"last_seen":1}"#).unwrap();
        assert!(i.value.is_nan());
    }

    #[tokio::test]
    async fn a_state_file_that_does_not_parse_is_set_aside() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(dir.join("alerts")).unwrap();
        std::fs::write(dir.join("alerts/state.json"), "{ not json").unwrap();
        let a = Alerts::new(dir.join("alerts.yaml"), &dir);
        assert!(a.state.lock().await.instances.is_empty());
        let aside: Vec<String> = std::fs::read_dir(dir.join("alerts"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("state.json.corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(std::fs::read_to_string(dir.join("alerts").join(&aside[0])).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_invalid_rules_file_at_startup_keeps_the_state_and_the_outbox() {
        let dir = temp_dir("badyaml");
        std::fs::create_dir_all(&dir).unwrap();
        let yaml = dir.join("alerts.yaml");
        let good = r#"
defaults: { group_wait: 0s, notify: [hook] }
channels: { hook: { type: webhook, url_env: ATALAYA_TEST_HOOK_NOT_SET } }
rules:
  - { id: a, title: Disk full, severity: warning, expr: x, summary: "full" }
"#;
        std::fs::write(&yaml, good).unwrap();
        {
            let a = Alerts::new(yaml.clone(), &dir);
            let mut st = a.state.lock().await.clone();
            let i = firing("a", &[("instance", "host-1")], 1.0);
            st.instances.insert(instance_key("a", &i.labels), i);
            let tr = Transition {
                ts: 1,
                rule: "a".into(),
                labels: labels(&[("instance", "host-1")]),
                from: "pending".into(),
                to: "firing".into(),
                value: 1.0,
                since: None,
            };
            let cfg = a.config().await;
            a.finish_cycle(&cfg, st, vec![tr], now()).await;
        }
        // A typo in the file, and a restart
        std::fs::write(&yaml, "rules: [ {").unwrap();
        let app = test_app(&yaml, &dir);
        app.alerts.tick(&app).await;
        app.alerts.deliver(None).await;
        assert_eq!(app.alerts.state.lock().await.instances.len(), 1, "what was firing is still there");
        assert_eq!(app.alerts.pending().await, 1, "the notification waits for its channel");
        assert_eq!(app.alerts.last_tick(), None, "/readyz says no cycle ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rule_with_an_invalid_expression_makes_the_file_invalid() {
        let dir = temp_dir("badexpr");
        std::fs::create_dir_all(&dir).unwrap();
        for expr in ["rate(x[5m]", "rate(x[1e30])", "sum by (instance) (rate(x[$__rate_interval])) > 0"] {
            let yaml = dir.join("alerts.yaml");
            std::fs::write(
                &yaml,
                format!("channels: {{ default: {{ type: log }} }}\nrules:\n  - {{ id: a, title: t, expr: '{expr}' }}\n"),
            )
            .unwrap();
            let r = load_config(&yaml);
            if expr.contains("__rate_interval") {
                assert!(r.is_ok(), "{expr}: {:?}", r.err());
            } else {
                assert!(r.is_err(), "{expr} loads");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cards_of_alerts_without_labels_have_no_empty_section() {
        let cfg = slack_cfg();
        let fire = tr("disk-full", &[], "firing", 1000, Some(1000), 1.0);
        let res = tr("disk-full", &[], "resolved", 2000, Some(1000), 0.0);
        for cards in [
            slack_cards(&cfg, &[&res], &HashMap::new(), None),
            slack_cards(&cfg, &[&fire, &res], &HashMap::new(), None),
        ] {
            for card in &cards {
                assert!(empty_section(card).is_none(), "empty section in {card}");
            }
        }
    }

    /// The first section whose text is empty, as Slack's validation finds it
    fn empty_section(v: &Value) -> Option<&Value> {
        match v {
            Value::Object(m) => {
                if m.get("type").and_then(Value::as_str) == Some("section")
                    && m.get("text").is_some_and(|t| t["text"].as_str().is_some_and(|s| s.trim().is_empty()))
                {
                    return Some(v);
                }
                m.values().find_map(empty_section)
            }
            Value::Array(a) => a.iter().find_map(empty_section),
            _ => None,
        }
    }

    /// A Slack webhook: 400 for a card with an empty section (as Slack), 500 once for a card whose
    /// text says FLAKY, 200 for the rest. Returns its URL and the texts of the cards it accepted
    type Accepted = Arc<std::sync::Mutex<Vec<String>>>;

    async fn fake_slack() -> (String, Accepted) {
        use axum::{Json, Router, extract::State as St, http::StatusCode, routing::post};
        let accepted: Accepted = Arc::default();
        let flaked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let app = Router::new()
            .route(
                "/hook",
                post(
                    |St((acc, flaked)): St<(Accepted, Arc<std::sync::atomic::AtomicBool>)>, Json(card): Json<Value>| async move {
                        let text = card["text"].as_str().unwrap_or_default().to_owned();
                        if empty_section(&card).is_some() {
                            return (StatusCode::BAD_REQUEST, "invalid_blocks");
                        }
                        if text.contains("FLAKY") && !flaked.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            return (StatusCode::INTERNAL_SERVER_ERROR, "oops");
                        }
                        acc.lock().unwrap().push(text);
                        (StatusCode::OK, "ok")
                    },
                ),
            )
            .with_state((accepted.clone(), flaked));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/hook"), accepted)
    }

    #[tokio::test]
    async fn slack_retries_only_the_cards_that_did_not_go_through() {
        let (url, accepted) = fake_slack().await;
        let http = reqwest::Client::new();
        let card = |t: &str| json!({ "text": t, "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": t } }] });
        let bad = json!({ "text": "bad", "blocks": [{ "type": "section", "text": { "type": "mrkdwn", "text": "" } }] });
        let cards = [card("one"), bad, card("two"), card("FLAKY three"), card("four")];
        let refs: Vec<&Value> = cards.iter().collect();
        let out = send_slack(&http, &url, &refs).await;
        assert_eq!(out.done, 3, "one, the rejected card and two are settled");
        assert_eq!(out.rejected.len(), 1);
        assert!(out.error.is_some(), "FLAKY three failed with a 500");
        let out = send_slack(&http, &url, &refs[out.done..]).await;
        assert_eq!((out.done, out.error.is_none()), (2, true));
        assert_eq!(*accepted.lock().unwrap(), ["one", "two", "FLAKY three", "four"], "each card posted once");
    }

    /// End to end through the outbox: a resolved alert without labels reaches Slack, and a card that
    /// went through is not posted again when a later one fails
    #[tokio::test]
    async fn slack_delivery_settles_each_card_on_its_own() {
        let (url, accepted) = fake_slack().await;
        let var = "ATALAYA_TEST_SLACK_DELIVERY_URL";
        // SAFETY: a variable only this test reads, set before anything reads it
        unsafe { std::env::set_var(var, &url) };
        let dir = temp_dir("slackdelivery");
        std::fs::create_dir_all(&dir).unwrap();
        let yaml = dir.join("alerts.yaml");
        std::fs::write(
            &yaml,
            format!(
                r#"
defaults: {{ group_wait: 0s, notify: [slack] }}
channels: {{ slack: {{ type: slack, url_env: {var} }} }}
rules:
  - {{ id: quiet, title: Queue, severity: warning, expr: x, summary: "queued" }}
  - {{ id: ok, title: Disk, severity: critical, expr: y, summary: "full" }}
  - {{ id: flaky, title: FLAKY memory, severity: warning, expr: z, summary: "high" }}
"#
            ),
        )
        .unwrap();
        let a = Alerts::new(yaml, &dir);
        let cfg = a.config().await;
        let st = a.state.lock().await.clone();
        // Cards in order: ok (critical), FLAKY (warning, fails once with a 500), quiet resolved
        let trs = vec![
            tr("quiet", &[], "resolved", now(), Some(now() - 600), 0.0),
            tr("ok", &[("instance", "host-1")], "firing", now(), Some(now()), 99.0),
            tr("flaky", &[("instance", "host-1")], "firing", now(), Some(now()), 97.0),
        ];
        a.finish_cycle(&cfg, st, trs, now()).await;
        a.deliver(None).await;
        assert_eq!(a.pending().await, 2, "ok went through; FLAKY and what follows wait");
        for p in a.queue.lock().await.iter_mut() {
            p.next_try = 0;
        }
        a.deliver(None).await;
        assert_eq!(a.pending().await, 0, "{:?}", accepted.lock().unwrap());
        let texts = accepted.lock().unwrap().clone();
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert_eq!(texts.iter().filter(|t| t.contains("Disk")).count(), 1, "ok was not posted again");
        assert_eq!(texts.iter().filter(|t| t.contains("FLAKY")).count(), 1);
        assert_eq!(
            texts.iter().filter(|t| t.contains("RESOLVED")).count(),
            1,
            "the resolved card without labels went through, once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
