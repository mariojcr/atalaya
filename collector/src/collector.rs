// SPDX-FileCopyrightText: 2026 Mario Campos <https://github.com/mariojcr>
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::Mutex;
use xxhash_rust::xxh3::xxh3_64;

use crate::config::Config;
use crate::nomad::{AllocInfo, Nomad};
use crate::prom::{self, Descriptor, Kind, Labels, Scrape};
use crate::rules::Rules;
use crate::sink::Sink;
use crate::{chrony, host, smart};

/// Series and descriptors already sent (re-sent every hour to refresh
/// LastSeen), and what each source wrote last.
pub(crate) struct Registry {
    pub(crate) series: HashMap<u64, Instant>,
    pub(crate) descriptors: HashMap<String, Instant>,
    /// Series each source (a scrape target, or a reader of the host) wrote last
    /// time, with their metric: one that is missing the next time is stale
    sources: HashMap<String, HashMap<u64, String>>,
    /// The scrape targets of the last round: a target that is gone (its
    /// allocation stopped) leaves all its series stale
    targets: HashSet<String>,
    /// Targets already warned about for invalid metric names (once per refresh period)
    invalid_names_reported: HashSet<String>,
    pruned: Instant,
}

pub(crate) const REFRESH: Duration = Duration::from_secs(3600);

/// Most a scrape may return: a larger answer fails that scrape instead of
/// filling the collector's memory
const MAX_SCRAPE: usize = 32 << 20;

/// The client for scrapes: a short deadline, the cluster's CA if there is one,
/// and no redirects: a target found in Nomad is scraped only at its
/// allocation's own address, and a redirect would take the scrape anywhere else.
/// It says who it is: ClickHouse's and Keeper's /metrics answer 500 ("Not found:
/// User-Agent") to a request without one.
pub(crate) fn scrape_client(ca: Option<&reqwest::Certificate>) -> reqwest::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .user_agent(concat!("atalaya-collector/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(ca) = ca {
        b = b.add_root_certificate(ca.clone());
    }
    b.build()
}

async fn read_body(mut resp: reqwest::Response, max: usize) -> anyhow::Result<String> {
    let over = || anyhow::anyhow!("response over {} MiB", max >> 20);
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(over());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > max {
            return Err(over());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

impl Registry {
    pub(crate) fn new() -> Self {
        Self {
            series: HashMap::new(),
            descriptors: HashMap::new(),
            sources: HashMap::new(),
            targets: HashSet::new(),
            invalid_names_reported: HashSet::new(),
            pruned: Instant::now(),
        }
    }

    /// Forgets series and descriptors not sent for two refresh periods. A live
    /// one is re-sent every period, so only what stopped reporting goes; without
    /// this the maps keep every series that ever existed.
    fn prune(&mut self, now: Instant) {
        if now.duration_since(self.pruned) < REFRESH {
            return;
        }
        self.pruned = now;
        self.series.retain(|_, t| now.duration_since(*t) <= 2 * REFRESH);
        self.descriptors.retain(|_, t| now.duration_since(*t) <= 2 * REFRESH);
        self.invalid_names_reported.clear();
    }
}

pub(crate) fn series_id(metric: &str, service: &str, resource: &Labels, labels: &Labels) -> u64 {
    let mut key = String::with_capacity(256);
    for part in [metric, service] {
        key.push_str(part);
        key.push('\u{1f}');
    }
    for map in [resource, labels] {
        for (k, v) in map {
            key.push_str(k);
            key.push('=');
            key.push_str(v);
            key.push('\u{1e}');
        }
        key.push('\u{1f}');
    }
    xxh3_64(key.as_bytes())
}

pub(crate) struct Collector {
    pub(crate) cfg: Config,
    pub(crate) sink: Arc<Sink>,
    pub(crate) nomad: Option<Nomad>,
    pub(crate) http: reqwest::Client,
    pub(crate) rules: Mutex<Rules>,
    pub(crate) host: Option<Arc<std::sync::Mutex<host::Host>>>,
    pub(crate) registry: Mutex<Registry>,
    pub(crate) stats: Mutex<BTreeMap<String, f64>>,
    /// The last Nomad targets discovered without error (see `discovered`)
    pub(crate) last_targets: Mutex<Option<Vec<crate::nomad::Target>>>,
}

/// Resource of a target discovered in Nomad: the host plus the Nomad service,
/// task group and allocation index, so the replicas and services of one job
/// stay apart (the server turns them into the PromQL labels `nomad_service`,
/// `nomad_group` and `nomad_alloc_index`). Outside `default`, its namespace
/// too (`nomad_namespace`), so two jobs with the same name in two namespaces
/// do not share series; not in `default`, whose series were written without
/// it and would start over (the resource is part of a series' identity).
fn nomad_resource(host: &Labels, service: &str, alloc: Option<AllocInfo>) -> Labels {
    let mut res = host.clone();
    res.insert("nomad.service".into(), service.to_owned());
    if let Some(a) = alloc {
        res.insert("nomad.group".into(), a.group);
        res.insert("nomad.alloc_index".into(), a.index);
        if !a.namespace.is_empty() && a.namespace != "default" {
            res.insert("nomad.namespace".into(), a.namespace);
        }
    }
    res
}

const MAX_TOKEN: u64 = 4096;

/// The bearer token in a file: read on every scrape (a few bytes), so a
/// rotated one is picked up without a restart. Errors name the file, never
/// its content.
fn bearer(path: &std::path::Path) -> anyhow::Result<reqwest::header::HeaderValue> {
    use std::io::Read;
    let failed = |e: std::io::Error| anyhow::anyhow!("reading its token {}: {e}", path.display());
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(failed)?
        .take(MAX_TOKEN + 1)
        .read_to_string(&mut text)
        .map_err(failed)?;
    anyhow::ensure!(text.len() as u64 <= MAX_TOKEN, "its token {} is over {MAX_TOKEN} bytes", path.display());
    let token = text.trim();
    anyhow::ensure!(!token.is_empty(), "its token {} is empty", path.display());
    let mut v = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| anyhow::anyhow!("its token {} is not a valid header value", path.display()))?;
    v.set_sensitive(true);
    Ok(v)
}

/// The source of a target's own `up` and `scrape_duration_seconds`
fn up_source(url: &str) -> String {
    format!("up {url}")
}

impl Collector {
    /// Staleness markers, as Prometheus writes them: a series that a source
    /// stops writing is marked at that time, and PromQL stops taking its last
    /// value from then on (instead of for the whole lookback, 5 minutes).
    fn mark_stale(&self, gone: impl IntoIterator<Item = (u64, String)>, now: i64) {
        for (id, metric) in gone {
            self.sink.push("stale", json!({"Metric": metric, "SeriesId": id, "Time": now}));
        }
    }

    fn stale_source(&self, reg: &mut Registry, source: &str, now: i64) {
        if let Some(gone) = reg.sources.remove(source) {
            self.mark_stale(gone, now);
        }
    }

    /// Writes a scrape: new descriptors and series, and the points. With a
    /// source, the series it wrote last time and not now are marked stale.
    pub(crate) async fn write(&self, service: &str, resource: &Labels, scrape: Scrape, now: i64, source: Option<&str>) {
        let mut reg = self.registry.lock().await;
        let t = Instant::now();
        reg.prune(t);
        for (metric, d) in &scrape.descriptors {
            if reg.descriptors.get(metric).is_none_or(|s| t.duration_since(*s) > REFRESH) {
                reg.descriptors.insert(metric.clone(), t);
                self.push_descriptor(metric, d, now);
            }
        }
        let mut points = 0u64;
        let mut written = HashMap::new();
        for s in scrape.scalars {
            if !s.value.is_finite() {
                continue;
            }
            let id = series_id(&s.metric, service, resource, &s.labels);
            if source.is_some() {
                written.insert(id, s.metric.clone());
            }
            if reg.series.get(&id).is_none_or(|x| t.duration_since(*x) > REFRESH) {
                reg.series.insert(id, t);
                self.sink.push(
                    "series",
                    json!({"SeriesId": id, "Metric": s.metric, "Service": service, "Resource": resource, "Labels": s.labels, "Bounds": [], "LastSeen": now}),
                );
            }
            self.sink.push(
                "points",
                json!({"Metric": s.metric, "SeriesId": id, "Time": now, "Value": s.value, "Counter": s.counter}),
            );
            points += 1;
        }
        for d in scrape.distributions {
            let id = series_id(&d.metric, service, resource, &d.labels);
            if source.is_some() {
                written.insert(id, d.metric.clone());
            }
            if reg.series.get(&id).is_none_or(|x| t.duration_since(*x) > REFRESH) {
                reg.series.insert(id, t);
                self.sink.push(
                    "series",
                    json!({"SeriesId": id, "Metric": d.metric, "Service": service, "Resource": resource, "Labels": d.labels, "Bounds": d.bounds, "LastSeen": now}),
                );
            }
            self.sink.push(
                "dist_points",
                json!({"Metric": d.metric, "SeriesId": id, "Time": now, "Count": d.count, "Sum": d.sum, "Buckets": d.buckets}),
            );
            points += 1;
        }
        if let Some(src) = source {
            let before = reg.sources.insert(src.to_owned(), written).unwrap_or_default();
            let now_written = &reg.sources[src];
            self.mark_stale(before.into_iter().filter(|(id, _)| !now_written.contains_key(id)), now);
        }
        drop(reg);
        *self.stats.lock().await.entry("points".into()).or_default() += points as f64;
    }

    pub(crate) fn push_descriptor(&self, metric: &str, d: &Descriptor, now: i64) {
        self.sink.push(
            "metric_descriptors",
            json!({"Metric": metric, "Kind": d.kind.as_str(), "Unit": d.unit, "Description": d.help, "Updated": now}),
        );
    }

    pub(crate) async fn scrape_one(&self, service: String, url: String, token: Option<PathBuf>, resource: Labels, now: i64) {
        let started = Instant::now();
        let result = async {
            let mut req = self.http.get(&url);
            if let Some(path) = &token {
                req = req.header(reqwest::header::AUTHORIZATION, bearer(path)?);
            }
            let resp = req.send().await?;
            // Anything but a 2xx is a failed scrape, a redirect too (it is not followed)
            anyhow::ensure!(resp.status().is_success(), "HTTP {}", resp.status());
            let text = read_body(resp, MAX_SCRAPE).await?;
            anyhow::Ok(prom::parse(&text))
        }
        .await;
        let up = match result {
            Ok(s) => {
                if s.invalid_names > 0 && self.registry.lock().await.invalid_names_reported.insert(url.clone()) {
                    tracing::warn!(
                        "scraping {url}: dropped {} samples whose metric name is not valid, such as {:?}",
                        s.invalid_names,
                        s.invalid_example
                    );
                }
                let s = self.rules.lock().await.apply(&service, &url, s);
                self.write(&service, &resource, s, now, Some(&url)).await;
                1.0
            }
            Err(e) => {
                tracing::warn!("scraping {url}: {e:#}");
                *self.stats.lock().await.entry("scrape_errors".into()).or_default() += 1.0;
                // As in Prometheus, a failed scrape leaves its series stale
                self.stale_source(&mut *self.registry.lock().await, &url, now);
                0.0
            }
        };
        // up and scrape_duration_seconds as in Prometheus: on the target's own
        // series
        let mut s = Scrape::default();
        for (metric, value) in [("up", up), ("scrape_duration_seconds", started.elapsed().as_secs_f64())] {
            s.descriptors.insert(
                metric.to_owned(),
                Descriptor {
                    kind: Kind::Gauge,
                    unit: String::new(),
                    help: String::new(),
                },
            );
            s.scalars.push(prom::Scalar {
                metric: metric.to_owned(),
                labels: Labels::new(),
                value,
                counter: false,
            });
        }
        self.write(&service, &resource, s, now, Some(&up_source(&url))).await;
    }

    pub(crate) async fn self_metric(&self, metric: &str, resource: &Labels, value: f64, counter: bool, now: i64) {
        let mut s = Scrape::default();
        s.descriptors.insert(
            metric.to_owned(),
            Descriptor {
                kind: if counter { Kind::Cumulative } else { Kind::Gauge },
                unit: String::new(),
                help: String::new(),
            },
        );
        s.scalars.push(prom::Scalar {
            metric: metric.to_owned(),
            labels: Labels::new(),
            value,
            counter,
        });
        self.write("atalaya-collector", resource, s, now, None).await;
    }

    /// The Nomad targets to scrape this round, and whether the list is complete. A failed discovery
    /// reuses the last list that worked, which may be out of date, so nothing in it counts as gone
    async fn discovered(&self, found: anyhow::Result<Vec<crate::nomad::Target>>) -> (Vec<crate::nomad::Target>, bool) {
        let mut last = self.last_targets.lock().await;
        match found {
            Ok(targets) => {
                *last = Some(targets.clone());
                (targets, true)
            }
            Err(e) => {
                let kept = last.clone().unwrap_or_default();
                tracing::warn!("discovering Nomad services: {e:#}; scraping the {} targets found last time", kept.len());
                (kept, false)
            }
        }
    }

    pub(crate) async fn scrape_all(self: &Arc<Self>) {
        let host: Labels = [("host.name".to_owned(), self.cfg.node.clone())].into();
        let mut jobs = Vec::new();
        for t in self.cfg.scrape.static_targets.iter().filter(|_| self.cfg.scrape.enabled) {
            jobs.push((t.service.clone(), t.url.clone(), t.token_file.clone(), host.clone()));
        }
        let mut complete = true;
        // With scraping off, Nomad is still there for the allocation logs, but nothing is discovered
        if let Some(nomad) = self.nomad.as_ref().filter(|_| self.cfg.scrape.enabled) {
            let (targets, full) = self.discovered(nomad.targets().await).await;
            complete = full;
            for t in targets {
                let res = nomad_resource(&host, &t.service, nomad.alloc(&t.alloc).await);
                jobs.push((t.job, t.url, t.token, res));
            }
        }
        // Taken after discovery, which can last seconds and would skew rates
        let now = chrono::Utc::now().timestamp();
        let targets: HashSet<String> = jobs.iter().map(|(_, url, _, _)| url.clone()).collect();
        let mut handles: Vec<_> = Vec::new();
        if let Some(h) = self.host.clone() {
            handles.push(self.read_host("sysfs", &host, now, move || h.lock().unwrap().collect()));
        }
        if self.cfg.host.enabled && self.cfg.host.chrony.enabled {
            let addr = self.cfg.host.chrony.address;
            handles.push(self.read_host("chronyd", &host, now, move || chrony::collect(addr)));
        }
        handles.extend(jobs.into_iter().map(|(service, url, token, res)| {
            let me = self.clone();
            tokio::spawn(async move { me.scrape_one(service, url, token, res, now).await })
        }));
        for h in handles {
            let _ = h.await;
        }
        self.round_done(&mut *self.registry.lock().await, targets, complete, now);
    }

    /// Marks stale the series of targets gone since the last round. Without a
    /// complete list of targets (discovery failed) none counts as gone.
    fn round_done(&self, reg: &mut Registry, targets: HashSet<String>, complete: bool, now: i64) {
        if !complete {
            reg.targets.extend(targets);
            return;
        }
        for url in reg.targets.difference(&targets).cloned().collect::<Vec<_>>() {
            self.stale_source(reg, &url, now);
            self.stale_source(reg, &up_source(&url), now);
        }
        reg.targets = targets;
    }

    /// Reads a host source off the async runtime and writes it as service `host`
    fn read_host(
        self: &Arc<Self>,
        source: &'static str,
        res: &Labels,
        now: i64,
        read: impl FnOnce() -> Scrape + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        let res = res.clone();
        tokio::spawn(async move {
            match tokio::task::spawn_blocking(read).await {
                Ok(s) => {
                    let s = me.rules.lock().await.apply(host::SERVICE, source, s);
                    me.write(host::SERVICE, &res, s, now, Some(source)).await;
                }
                Err(e) => tracing::warn!("reading {source}: {e}"),
            }
        })
    }

    pub(crate) async fn smart_all(&self) {
        let now = chrono::Utc::now().timestamp();
        let host: Labels = [("host.name".to_owned(), self.cfg.node.clone())].into();
        let mut s = Scrape::default();
        for d in smart::devices(&self.cfg.host.root.join("sys")) {
            match smart::run(&self.cfg.host.smart.smartctl, &d.path).await {
                Some(v) => smart::parse(&d.name, d.rotational, &v, &mut s),
                None => tracing::warn!("smartctl {}: no data", d.path),
            }
        }
        let s = self.rules.lock().await.apply(host::SERVICE, "smartctl", s);
        self.write(host::SERVICE, &host, s, now, Some("smartctl")).await;
    }

    pub(crate) async fn report(&self) {
        let now = chrono::Utc::now().timestamp();
        let res: Labels = [("host.name".to_owned(), self.cfg.node.clone())].into();
        let st = &self.sink.stats;
        let local = self.stats.lock().await.clone();
        for (m, v, c) in [
            ("atalaya_collector_rows_sent_total", st.rows_sent.load(Ordering::Relaxed) as f64, true),
            ("atalaya_collector_batches_sent_total", st.batches_sent.load(Ordering::Relaxed) as f64, true),
            ("atalaya_collector_send_errors_total", st.send_errors.load(Ordering::Relaxed) as f64, true),
            (
                "atalaya_collector_spooled_batches_total",
                st.spooled_batches.load(Ordering::Relaxed) as f64,
                true,
            ),
            (
                "atalaya_collector_dropped_batches_total",
                st.dropped_batches.load(Ordering::Relaxed) as f64,
                true,
            ),
            ("atalaya_collector_spool_bytes", st.spool_bytes.load(Ordering::Relaxed) as f64, false),
            ("atalaya_collector_dropped_rows_total", st.dropped_rows.load(Ordering::Relaxed) as f64, true),
            ("atalaya_collector_points_total", local.get("points").copied().unwrap_or(0.0), true),
            ("atalaya_collector_log_lines_total", local.get("log_lines").copied().unwrap_or(0.0), true),
            ("atalaya_collector_syslog_lines_total", local.get("syslog_lines").copied().unwrap_or(0.0), true),
            (
                "atalaya_collector_log_lines_truncated_total",
                local.get("log_lines_truncated").copied().unwrap_or(0.0),
                true,
            ),
            (
                "atalaya_collector_scrape_errors_total",
                local.get("scrape_errors").copied().unwrap_or(0.0),
                true,
            ),
        ] {
            self.self_metric(m, &res, v, c, now).await;
        }
        if let Some(st) = &self.sink.victoria_stats {
            for (m, v, c) in [
                ("atalaya_collector_victoria_rows_sent_total", st.rows_sent.load(Ordering::Relaxed) as f64, true),
                (
                    "atalaya_collector_victoria_send_errors_total",
                    st.send_errors.load(Ordering::Relaxed) as f64,
                    true,
                ),
                (
                    "atalaya_collector_victoria_spooled_batches_total",
                    st.spooled_batches.load(Ordering::Relaxed) as f64,
                    true,
                ),
                (
                    "atalaya_collector_victoria_dropped_batches_total",
                    st.dropped_batches.load(Ordering::Relaxed) as f64,
                    true,
                ),
                ("atalaya_collector_victoria_spool_bytes", st.spool_bytes.load(Ordering::Relaxed) as f64, false),
                (
                    "atalaya_collector_victoria_dropped_rows_total",
                    st.dropped_rows.load(Ordering::Relaxed) as f64,
                    true,
                ),
            ] {
                self.self_metric(m, &res, v, c, now).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An HTTP server answering every request with `body`, with or without a
    /// Content-Length (without one, the body runs until the connection closes)
    async fn serving(body: Vec<u8>, length: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = Arc::new(body);
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let head = if length {
                        format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len())
                    } else {
                        "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_owned()
                    };
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}/metrics")
    }

    #[tokio::test]
    async fn a_scrape_answer_past_the_limit_fails_instead_of_filling_memory() {
        let http = reqwest::Client::new();
        let small = b"up 1\n".to_vec();
        let url = serving(small.clone(), true).await;
        assert_eq!(read_body(http.get(&url).send().await.unwrap(), 1024).await.unwrap(), "up 1\n");
        // Announced too big, or growing past the limit with no length announced
        for length in [true, false] {
            let url = serving(vec![b'#'; 4096], length).await;
            let err = read_body(http.get(&url).send().await.unwrap(), 1024).await.unwrap_err();
            assert!(err.to_string().contains("response over"), "{err}");
        }
    }

    #[tokio::test]
    async fn a_scrape_does_not_follow_a_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let elsewhere = serving(b"secret 1\n".to_vec(), true).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let head = format!("HTTP/1.1 302 Found\r\nlocation: {elsewhere}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(head.as_bytes()).await;
            }
        });
        let resp = scrape_client(None).unwrap().get(format!("http://{addr}/metrics")).send().await.unwrap();
        assert_eq!(resp.status(), 302, "the redirect is the answer, not followed");
    }

    #[tokio::test]
    async fn a_scrape_says_who_it_is() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let request = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        scrape_client(None).unwrap().get(format!("http://{addr}/metrics")).send().await.unwrap();
        let request = request.await.unwrap();
        assert!(request.contains("\r\nuser-agent: atalaya-collector/"), "{request}");
    }

    #[tokio::test]
    async fn a_scrape_sends_its_token_and_without_it_is_not_sent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/metrics", listener.local_addr().unwrap());
        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nup 1\n").await;
            }
        });
        let dir = std::env::temp_dir().join(format!("atalaya-collector-token-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("metrics");
        std::fs::write(&token, "s3cret\n").unwrap();
        let (c, _) = collector("token");

        c.scrape_one("scan".into(), url.clone(), Some(token.clone()), Labels::new(), 100).await;
        let request = requests.recv().await.unwrap();
        assert!(request.contains("\r\nauthorization: bearer s3cret\r\n"), "{request}");
        c.scrape_one("web".into(), url.clone(), None, Labels::new(), 100).await;
        assert!(!requests.recv().await.unwrap().contains("authorization"), "no token, no header");

        // Gone or empty (a template not rendered yet): the scrape fails without
        // reaching the target
        std::fs::write(&token, " \n").unwrap();
        c.scrape_one("scan".into(), url.clone(), Some(token.clone()), Labels::new(), 115).await;
        c.scrape_one("scan".into(), url, Some(dir.join("missing")), Labels::new(), 130).await;
        assert!(requests.try_recv().is_err(), "nothing was sent");
        assert_eq!(c.stats.lock().await.get("scrape_errors"), Some(&2.0));
        let err = bearer(&token).unwrap_err().to_string();
        assert!(err.contains("is empty") && err.contains(&token.display().to_string()), "{err}");
        std::fs::write(&token, "s3cret\nwith a line break").unwrap();
        assert!(!bearer(&token).unwrap_err().to_string().contains("s3cret"), "errors never carry the token");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_static_target_sends_its_token_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nup 1\n").await;
            }
        });
        let dir = std::env::temp_dir().join(format!("atalaya-collector-static-token-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("plane");
        std::fs::write(&token, "pl4ne\n").unwrap();
        let (mut c, _) = collector("static-token");
        c.cfg.scrape.static_targets = vec![
            crate::config::StaticTarget {
                service: "plane".into(),
                url: format!("http://{addr}/metrics"),
                token_file: Some(token),
            },
            crate::config::StaticTarget {
                service: "web".into(),
                url: format!("http://{addr}/web"),
                token_file: None,
            },
        ];
        Arc::new(c).scrape_all().await;
        let mut got = vec![requests.recv().await.unwrap(), requests.recv().await.unwrap()];
        got.sort();
        assert!(
            got[0].starts_with("get /metrics ") && got[0].contains("\r\nauthorization: bearer pl4ne\r\n"),
            "{got:?}"
        );
        assert!(got[1].starts_with("get /web ") && !got[1].contains("authorization"), "{got:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn with_scraping_off_no_target_is_asked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (mut c, _) = collector("scrape-off");
        // Validation forbids listing targets with scraping off; set them by hand to see they are skipped
        c.cfg.scrape.enabled = false;
        c.cfg.scrape.static_targets = vec![crate::config::StaticTarget {
            service: "web".into(),
            url: format!("http://{addr}/metrics"),
            token_file: None,
        }];
        let c = Arc::new(c);
        c.scrape_all().await;
        let asked = tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
        assert!(asked.is_err(), "the target was scraped");
        // (the host readers, chronyd here, carry on: they are not scrapes)
        let target = addr.to_string();
        let keys: Vec<String> = c.registry.lock().await.sources.keys().cloned().collect();
        assert!(
            !keys.iter().any(|k| k.contains(&target)),
            "no up nor scrape_duration_seconds without scraping: {keys:?}"
        );

        // The same collector with scraping on asks the target and writes its up
        let (mut on, _) = collector("scrape-on");
        on.cfg.scrape.static_targets = c.cfg.scrape.static_targets.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nup 1\n").await;
            }
        });
        let on = Arc::new(on);
        on.scrape_all().await;
        let keys: Vec<String> = on.registry.lock().await.sources.keys().cloned().collect();
        assert!(keys.iter().any(|k| k.contains(&target)), "scraping on writes the target's series: {keys:?}");
    }

    /// A collector without Nomad or host sources whose sink cannot send
    fn collector(name: &str) -> (Collector, Arc<Sink>) {
        let cfg: Config = serde_saphyr::from_str("node: h\nstate_dir: /s\nclickhouse: { url: 'http://127.0.0.1:1/', user: u }\n").unwrap();
        let dir = std::env::temp_dir().join(format!("atalaya-collector-{name}-{}", std::process::id()));
        let sink = Arc::new(
            Sink::new(
                "http://127.0.0.1:1/".into(),
                "u".into(),
                crate::sink::test_password(),
                "atalaya".into(),
                dir,
                1 << 20,
            )
            .unwrap(),
        );
        let c = Collector {
            rules: Mutex::new(Rules::new(&cfg.rules).unwrap()),
            cfg,
            sink: sink.clone(),
            nomad: None,
            http: scrape_client(None).unwrap(),
            host: None,
            registry: Mutex::new(Registry::new()),
            stats: Mutex::new(BTreeMap::new()),
            last_targets: Mutex::new(None),
        };
        (c, sink)
    }

    fn scrape(metrics: &[&str]) -> Scrape {
        let mut s = Scrape::default();
        for m in metrics {
            s.scalars.push(prom::Scalar {
                metric: (*m).to_owned(),
                labels: Labels::new(),
                value: 1.0,
                counter: false,
            });
        }
        s
    }

    /// (metric, time) of each staleness marker queued
    fn marked(sink: &Sink) -> Vec<(String, i64)> {
        let mut out: Vec<(String, i64)> = sink
            .stale_rows()
            .iter()
            .map(|r| (r["Metric"].as_str().unwrap().to_owned(), r["Time"].as_i64().unwrap()))
            .collect();
        out.sort();
        out
    }

    #[tokio::test]
    async fn a_failed_discovery_keeps_the_last_targets() {
        let (c, _) = collector("discovery");
        let t = crate::nomad::Target {
            job: "web".into(),
            service: "web".into(),
            url: "http://192.0.2.1/metrics".into(),
            alloc: "a1".into(),
            token: None,
        };
        let (got, complete) = c.discovered(Ok(vec![t.clone()])).await;
        assert_eq!((got.len(), complete), (1, true));
        let (got, complete) = c.discovered(Err(anyhow::anyhow!("leader election"))).await;
        assert_eq!(got.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(), [t.url.as_str()]);
        assert!(!complete, "a list that may be out of date marks nothing as gone");
    }

    #[tokio::test]
    async fn a_series_a_source_stops_writing_is_marked_stale() {
        let (c, sink) = collector("stale");
        let res = Labels::new();
        let url = "http://192.0.2.1/metrics";
        c.write("web", &res, scrape(&["a", "b"]), 100, Some(url)).await;
        assert!(marked(&sink).is_empty());
        c.write("web", &res, scrape(&["a"]), 115, Some(url)).await;
        assert_eq!(marked(&sink), [("b".to_owned(), 115)]);
        let row = &sink.stale_rows()[0];
        assert_eq!(row["SeriesId"].as_u64().unwrap(), series_id("b", "web", &res, &Labels::new()));
        // Without a source nothing is tracked
        c.write("web", &res, scrape(&[]), 130, None).await;
        assert_eq!(marked(&sink).len(), 1);
        // A failed scrape leaves everything its target wrote stale
        c.stale_source(&mut *c.registry.lock().await, url, 145);
        assert_eq!(marked(&sink), [("a".to_owned(), 145), ("b".to_owned(), 115)]);
    }

    #[tokio::test]
    async fn the_series_of_a_target_that_is_gone_are_marked_stale() {
        let (c, sink) = collector("gone");
        let res = Labels::new();
        let url = "http://192.0.2.2/metrics";
        c.write("web", &res, scrape(&["a"]), 100, Some(url)).await;
        c.write("web", &res, scrape(&["up"]), 100, Some(&up_source(url))).await;
        let round = |targets: &[&str]| targets.iter().map(|t| (*t).to_owned()).collect::<HashSet<_>>();
        c.round_done(&mut *c.registry.lock().await, round(&[url]), true, 100);
        // Discovery failed: the target is not in the list, but is not gone either
        c.round_done(&mut *c.registry.lock().await, round(&[]), false, 115);
        assert!(marked(&sink).is_empty());
        c.round_done(&mut *c.registry.lock().await, round(&[]), true, 130);
        assert_eq!(marked(&sink), [("a".to_owned(), 130), ("up".to_owned(), 130)]);
    }

    #[test]
    fn the_registry_forgets_what_stopped_reporting() {
        let start = Instant::now();
        let mut reg = Registry::new();
        reg.pruned = start;
        reg.series.insert(1, start);
        reg.descriptors.insert("gone".into(), start);
        reg.series.insert(2, start + REFRESH * 5 / 2);
        // Not due yet: nothing is forgotten before a refresh period has passed
        reg.prune(start + REFRESH / 2);
        assert_eq!(reg.series.len(), 2);
        reg.prune(start + 3 * REFRESH);
        assert!(!reg.series.contains_key(&1), "not sent for three periods");
        assert!(reg.series.contains_key(&2), "sent half a period ago");
        assert!(reg.descriptors.is_empty());
    }

    #[test]
    fn a_nomad_target_keeps_its_service_group_and_replica() {
        let host: Labels = [("host.name".to_owned(), "node-1".to_owned())].into();
        let alloc = AllocInfo {
            job: "web".into(),
            group: "api".into(),
            namespace: "default".into(),
            index: "2".into(),
            ..Default::default()
        };
        let res = nomad_resource(&host, "web-metrics", Some(alloc));
        let got: Vec<(&str, &str)> = res.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        // `instance` is the host in PromQL: the replica goes under its own name
        assert_eq!(
            got,
            [
                ("host.name", "node-1"),
                ("nomad.alloc_index", "2"),
                ("nomad.group", "api"),
                ("nomad.service", "web-metrics")
            ]
        );
        let scans = AllocInfo {
            namespace: "scans".into(),
            ..Default::default()
        };
        assert_eq!(
            nomad_resource(&host, "scan", Some(scans)).get("nomad.namespace").map(String::as_str),
            Some("scans")
        );
    }
}
