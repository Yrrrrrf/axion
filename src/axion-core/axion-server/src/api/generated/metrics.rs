//! Prometheus text metrics, one series set per route template.
//!
//! Each route holds its own atomics, resolved when a generation is built, so recording a request
//! takes no lock. Counters survive schema refreshes.

use axum::http::StatusCode;
use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

/// Histogram upper bounds in microseconds, with their label in seconds.
const BUCKETS: [(u64, &str); 11] = [
    (500, "0.0005"),
    (1_000, "0.001"),
    (2_500, "0.0025"),
    (5_000, "0.005"),
    (10_000, "0.01"),
    (25_000, "0.025"),
    (50_000, "0.05"),
    (100_000, "0.1"),
    (250_000, "0.25"),
    (1_000_000, "1"),
    (5_000_000, "5"),
];
const CLASSES: [&str; 5] = ["1xx", "2xx", "3xx", "4xx", "5xx"];

#[derive(Default)]
pub(super) struct RouteStats {
    status: [AtomicU64; CLASSES.len()],
    buckets: [AtomicU64; BUCKETS.len()],
    count: AtomicU64,
    micros: AtomicU64,
    passthrough: AtomicU64,
    shaped: AtomicU64,
}

impl RouteStats {
    pub(super) fn record(&self, status: StatusCode, elapsed: Duration) {
        let class = usize::from(status.as_u16() / 100).saturating_sub(1);
        if let Some(counter) = self.status.get(class) {
            counter.fetch_add(1, Relaxed);
        }
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        if let Some(i) = BUCKETS.iter().position(|(bound, _)| micros <= *bound) {
            self.buckets[i].fetch_add(1, Relaxed);
        }
        self.count.fetch_add(1, Relaxed);
        self.micros.fetch_add(micros, Relaxed);
    }

    /// Count a resource read by whether the database's JSON was forwarded untouched.
    pub(super) fn record_read(&self, passthrough: bool) {
        let counter = if passthrough {
            &self.passthrough
        } else {
            &self.shaped
        };
        counter.fetch_add(1, Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Registry {
    routes: Mutex<BTreeMap<(String, String), Arc<RouteStats>>>,
}

impl Registry {
    pub(super) fn route(&self, method: &str, path: &str) -> Arc<RouteStats> {
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        routes
            .entry((method.to_owned(), path.to_owned()))
            .or_default()
            .clone()
    }

    /// Prometheus text exposition format.
    pub(super) fn render(&self, pool: Option<(u64, u64)>) -> String {
        let routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        let used: Vec<_> = routes
            .iter()
            .filter(|(_, stats)| stats.count.load(Relaxed) > 0)
            .map(|((method, path), stats)| {
                let path = path.replace('\\', "\\\\").replace('"', "\\\"");
                (format!("method=\"{method}\",route=\"{path}\""), stats)
            })
            .collect();
        let mut out = String::new();
        out.push_str("# TYPE axion_requests_total counter\n");
        for (labels, stats) in &used {
            for (class, counter) in CLASSES.iter().zip(&stats.status) {
                let n = counter.load(Relaxed);
                if n > 0 {
                    let _ = writeln!(
                        out,
                        "axion_requests_total{{{labels},status=\"{class}\"}} {n}"
                    );
                }
            }
        }
        out.push_str("# TYPE axion_request_duration_seconds histogram\n");
        for (labels, stats) in &used {
            let mut cumulative = 0;
            for ((_, le), bucket) in BUCKETS.iter().zip(&stats.buckets) {
                cumulative += bucket.load(Relaxed);
                let _ = writeln!(
                    out,
                    "axion_request_duration_seconds_bucket{{{labels},le=\"{le}\"}} {cumulative}"
                );
            }
            let count = stats.count.load(Relaxed);
            let seconds = Duration::from_micros(stats.micros.load(Relaxed)).as_secs_f64();
            let _ = writeln!(
                out,
                "axion_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {count}"
            );
            let _ = writeln!(
                out,
                "axion_request_duration_seconds_sum{{{labels}}} {seconds}"
            );
            let _ = writeln!(
                out,
                "axion_request_duration_seconds_count{{{labels}}} {count}"
            );
        }
        out.push_str("# TYPE axion_reads_total counter\n");
        for (labels, stats) in &used {
            for (path, counter) in [
                ("passthrough", &stats.passthrough),
                ("shaped", &stats.shaped),
            ] {
                let n = counter.load(Relaxed);
                if n > 0 {
                    let _ = writeln!(out, "axion_reads_total{{{labels},path=\"{path}\"}} {n}");
                }
            }
        }
        if let Some((active, idle)) = pool {
            let _ = writeln!(out, "# TYPE axion_pool_connections gauge");
            let _ = writeln!(out, "axion_pool_connections{{state=\"active\"}} {active}");
            let _ = writeln!(out, "axion_pool_connections{{state=\"idle\"}} {idle}");
        }
        out
    }
}
