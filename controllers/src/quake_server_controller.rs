use crate::master;
use crate::metrics::{self, Metrics};
use crate::prelude::*;
use crate::registry::Registry;
use anyhow::Context as _;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::*;

pub struct Context {
    pub client: Client,
    pub config: Config,
    pub registry: Arc<Registry>,
    pub metrics: Metrics,
    /// Held while allocating a port so concurrent reconciles can't pick the same one.
    pub port_lock: Mutex<()>,
}

/// Runs the controller and the master server until a shutdown signal arrives.
pub async fn run(client: Client, config: Config) -> anyhow::Result<()> {
    // Only cache the objects this controller manages.
    let owned =
        watcher::Config::default().labels("app.kubernetes.io/managed-by=quake-kube-controller");

    let controller = Controller::new(Api::<QuakeServer>::all(client.clone()), Default::default())
        .owns(Api::<Deployment>::all(client.clone()), owned.clone())
        .owns(Api::<Service>::all(client.clone()), owned);

    // The master lists servers from the controller's cache.
    let registry = Registry::new(controller.store());
    let socket = UdpSocket::bind(("0.0.0.0", config.master.port)).await?;
    info!("master server listening on {}", socket.local_addr()?);
    tokio::spawn(registry.clone().poll());
    let master = master::serve(socket, registry.clone());

    let metrics = Metrics::default();
    let listener = TcpListener::bind(("0.0.0.0", config.metrics.port)).await?;
    info!("metrics listening on {}", listener.local_addr()?);
    let metrics_server = metrics::serve(
        listener,
        metrics.registry(controller.store(), registry.clone()),
    );

    let controller = controller
        .shutdown_on_signal()
        .run(
            reconcile,
            error_policy,
            Arc::new(Context {
                client,
                config,
                registry,
                metrics,
                port_lock: Mutex::new(()),
            }),
        )
        .for_each(|res| async move {
            if let Err(error) = res {
                warn!("reconcile failed: {error}");
            }
        });

    tokio::select! {
        _ = controller => Ok(()),
        res = master => Ok(res.context("master server failed")?),
        res = metrics_server => Ok(res.context("metrics server failed")?),
    }
}

async fn reconcile(quake_server: Arc<QuakeServer>, ctx: Arc<Context>) -> Result<Action> {
    let started = Instant::now();
    let result = quake_server.reconcile(ctx.clone()).await;
    ctx.metrics.reconciled(started.elapsed(), result.is_ok());
    // A server without a port never gets a pod, so say why in its status.
    if let Err(error @ Error::PortsExhausted(_)) = &result {
        let message = error.to_string();
        let status = quake_server.status.as_ref();
        if status.and_then(|s| s.message.as_ref()) != Some(&message) {
            let namespace = quake_server.namespace().unwrap_or_default();
            Api::<QuakeServer>::namespaced(ctx.client.clone(), &namespace)
                .patch_status(
                    &quake_server.name_any(),
                    &PatchParams::default(),
                    &Patch::Merge(serde_json::json!({ "status": { "message": message } })),
                )
                .await?;
        }
    }
    result
}

fn error_policy(_object: Arc<QuakeServer>, _error: &Error, _ctx: Arc<Context>) -> Action {
    Action::requeue(Duration::from_secs(5))
}
