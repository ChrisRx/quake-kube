//! The controller's Prometheus metrics: how many servers there are and who's playing on them,
//! from the same cache and server info the master lists servers from, and how reconciling is
//! going.

use crate::prelude::*;
use crate::registry::{Entry, Registry};
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use kube::runtime::reflector::{ObjectRef, Store};
use prometheus_client::collector::Collector;
use prometheus_client::encoding::text::encode;
use prometheus_client::encoding::{DescriptorEncoder, EncodeLabelSet, EncodeMetric};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{exponential_buckets, Histogram};
use prometheus_client::registry::{Registry as MetricRegistry, Unit};
use std::fmt;
use tokio::net::TcpListener;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ReadyLabels {
    ready: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ServerLabels {
    namespace: String,
    server: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ResultLabels {
    result: &'static str,
}

/// What the controller counts as it works. The servers and their players are read when
/// Prometheus scrapes instead, see [`Servers`].
#[derive(Clone, Debug)]
pub struct Metrics {
    reconciles: Family<ResultLabels, Counter>,
    reconcile_duration: Histogram,
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics {
            reconciles: Family::default(),
            // Reconciles are mostly API calls, so from 5ms to 10s.
            reconcile_duration: Histogram::new(exponential_buckets(0.005, 2.0, 12)),
        }
    }
}

impl Metrics {
    /// Records a finished reconcile.
    pub fn reconciled(&self, took: Duration, ok: bool) {
        let result = if ok { "ok" } else { "error" };
        self.reconciles
            .get_or_create(&ResultLabels { result })
            .inc();
        self.reconcile_duration.observe(took.as_secs_f64());
    }

    /// Returns everything /metrics serves.
    pub fn registry(&self, store: Store<QuakeServer>, registry: Arc<Registry>) -> MetricRegistry {
        let mut metrics = MetricRegistry::with_prefix("quake_kube");
        // Start both at zero, so errors can be alerted on from the first one.
        for result in ["ok", "error"] {
            self.reconciles
                .get_or_create(&ResultLabels { result })
                .inc_by(0);
        }
        metrics.register(
            "reconciles",
            "How many times servers were reconciled, by result",
            self.reconciles.clone(),
        );
        metrics.register_with_unit(
            "reconcile_duration",
            "How long reconciling a server took",
            Unit::Seconds,
            self.reconcile_duration.clone(),
        );
        metrics.register_collector(Box::new(Servers { store, registry }));
        metrics
    }
}

/// The servers and their players as of each scrape, so deleted servers leave no series behind.
struct Servers {
    store: Store<QuakeServer>,
    registry: Arc<Registry>,
}

impl fmt::Debug for Servers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Servers").finish_non_exhaustive()
    }
}

impl Collector for Servers {
    fn encode(&self, encoder: DescriptorEncoder) -> fmt::Result {
        encode_servers(encoder, &self.store.state(), |key| self.registry.get(key))
    }
}

fn encode_servers(
    mut encoder: DescriptorEncoder,
    servers: &[Arc<QuakeServer>],
    info: impl Fn(&ObjectRef<QuakeServer>) -> Option<Entry>,
) -> fmt::Result {
    let count = Family::<ReadyLabels, Gauge>::default();
    let players = Family::<ServerLabels, Gauge>::default();
    let bots = Family::<ServerLabels, Gauge>::default();
    let max_players = Family::<ServerLabels, Gauge>::default();

    let ready_labels = |ready: bool| ReadyLabels {
        ready: ready.to_string(),
    };
    // Have both even when there are none of one, so neither goes missing.
    for ready in [true, false] {
        count.get_or_create(&ready_labels(ready)).set(0);
    }
    for qs in servers {
        let ready = qs.status.as_ref().is_some_and(|status| status.ready);
        count.get_or_create(&ready_labels(ready)).inc();
        // A server that isn't ready may still have the info from before it stopped.
        let entry = info(&ObjectRef::from_obj(qs.as_ref())).filter(|_| ready);
        let Some(entry) = entry else {
            continue;
        };
        let number = |key: &str| entry.info.get(key)?.parse::<i64>().ok();
        let labels = ServerLabels {
            namespace: qs.namespace().unwrap_or_default(),
            server: qs.name_any(),
        };
        if let Some(clients) = number("clients") {
            // Without the count of humans, bots can't be told from people.
            let humans = number("g_humanplayers").unwrap_or(clients);
            players.get_or_create(&labels).set(humans);
            bots.get_or_create(&labels).set((clients - humans).max(0));
        }
        if let Some(max) = number("sv_maxclients") {
            max_players.get_or_create(&labels).set(max);
        }
    }

    count.encode(encoder.encode_descriptor(
        "servers",
        "How many QuakeServers there are, by whether they're running.",
        None,
        count.metric_type(),
    )?)?;
    for (name, help, family) in [
        (
            "server_players",
            "People playing on each running server, not counting bots.",
            &players,
        ),
        ("server_bots", "Bots on each running server.", &bots),
        (
            "server_max_players",
            "How many players, with bots, each running server has room for.",
            &max_players,
        ),
    ] {
        family.encode(encoder.encode_descriptor(name, help, None, family.metric_type())?)?;
    }
    Ok(())
}

/// Serves the metrics at /metrics until the listener fails.
pub async fn serve(listener: TcpListener, metrics: MetricRegistry) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/metrics", get(scrape))
        .with_state(Arc::new(metrics));
    axum::serve(listener, app).await?;
    Ok(())
}

async fn scrape(State(metrics): State<Arc<MetricRegistry>>) -> impl IntoResponse {
    let mut body = String::new();
    // Writing to a String can't fail.
    let _ = encode(&mut body, &metrics);
    (
        [(
            CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )],
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::Instant;

    fn server(name: &str, ready: bool) -> Arc<QuakeServer> {
        Arc::new(
            serde_json::from_value(json!({
                "apiVersion": "quake.kube/v1alpha1",
                "kind": "QuakeServer",
                "metadata": { "name": name, "namespace": "games" },
                "spec": {},
                "status": { "ready": ready },
            }))
            .unwrap(),
        )
    }

    fn entry(info: &[(&str, &str)]) -> Entry {
        Entry {
            address: None,
            info: (info.iter())
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            updated: Instant::now(),
        }
    }

    #[derive(Debug)]
    struct Fixed(Vec<Arc<QuakeServer>>, fn(&str) -> Option<Entry>);

    impl Collector for Fixed {
        fn encode(&self, encoder: DescriptorEncoder) -> fmt::Result {
            encode_servers(encoder, &self.0, |key| (self.1)(&key.name))
        }
    }

    fn scrape(servers: Vec<Arc<QuakeServer>>, info: fn(&str) -> Option<Entry>) -> String {
        let mut metrics = MetricRegistry::with_prefix("quake_kube");
        metrics.register_collector(Box::new(Fixed(servers, info)));
        let mut body = String::new();
        encode(&mut body, &metrics).unwrap();
        body
    }

    #[test]
    fn counts_servers_and_players() {
        let body = scrape(
            vec![
                server("duel", true),
                server("ffa", true),
                server("starting", false),
                server("silent", true),
            ],
            |name| match name {
                "duel" => Some(entry(&[
                    ("clients", "3"),
                    ("g_humanplayers", "2"),
                    ("sv_maxclients", "8"),
                ])),
                // No count of humans, so everyone counts as a player.
                "ffa" => Some(entry(&[("clients", "4")])),
                // Left over from before it stopped being ready.
                "starting" => Some(entry(&[("clients", "5"), ("g_humanplayers", "5")])),
                _ => None,
            },
        );
        for line in [
            "# TYPE quake_kube_servers gauge",
            r#"quake_kube_servers{ready="true"} 3"#,
            r#"quake_kube_servers{ready="false"} 1"#,
            r#"quake_kube_server_players{namespace="games",server="duel"} 2"#,
            r#"quake_kube_server_bots{namespace="games",server="duel"} 1"#,
            r#"quake_kube_server_max_players{namespace="games",server="duel"} 8"#,
            r#"quake_kube_server_players{namespace="games",server="ffa"} 4"#,
            r#"quake_kube_server_bots{namespace="games",server="ffa"} 0"#,
        ] {
            assert!(body.lines().any(|l| l == line), "no {line:?} in:\n{body}");
        }
        for absent in [
            "starting",
            "silent",
            r#"max_players{namespace="games",server="ffa"}"#,
        ] {
            assert!(!body.contains(absent), "{absent:?} in:\n{body}");
        }
    }

    #[test]
    fn has_both_server_counts_without_servers() {
        let body = scrape(vec![], |_| None);
        assert!(
            body.contains(r#"quake_kube_servers{ready="true"} 0"#),
            "{body}"
        );
        assert!(
            body.contains(r#"quake_kube_servers{ready="false"} 0"#),
            "{body}"
        );
    }

    #[tokio::test]
    async fn serves_metrics() {
        let mut metrics = MetricRegistry::with_prefix("quake_kube");
        metrics.register_collector(Box::new(Fixed(vec![server("duel", true)], |_| None)));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, metrics));

        // A plain socket, since reqwest needs a TLS provider installed even for HTTP.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = b"GET /metrics HTTP/1.1\r\nHost: metrics\r\nConnection: close\r\n\r\n";
        stream.write_all(request).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        for part in [
            "content-type: application/openmetrics-text",
            r#"quake_kube_servers{ready="true"} 1"#,
        ] {
            assert!(response.contains(part), "no {part:?} in:\n{response}");
        }
        assert!(response.ends_with("# EOF\n"), "{response}");
    }

    #[test]
    fn counts_reconciles() {
        let metrics = Metrics::default();
        let mut registry = MetricRegistry::with_prefix("quake_kube");
        registry.register("reconciles", "", metrics.reconciles.clone());
        registry.register_with_unit(
            "reconcile_duration",
            "",
            Unit::Seconds,
            metrics.reconcile_duration.clone(),
        );
        metrics.reconciled(Duration::from_millis(20), true);
        metrics.reconciled(Duration::from_millis(20), true);
        metrics.reconciled(Duration::from_secs(1), false);
        let mut body = String::new();
        encode(&mut body, &registry).unwrap();
        for line in [
            r#"quake_kube_reconciles_total{result="ok"} 2"#,
            r#"quake_kube_reconciles_total{result="error"} 1"#,
            "quake_kube_reconcile_duration_seconds_count 3",
        ] {
            assert!(body.lines().any(|l| l == line), "no {line:?} in:\n{body}");
        }
    }
}
