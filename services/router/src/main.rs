mod config;
mod context;
mod db;
mod gates;
mod graph;
mod http;
mod packs;
mod raptor;
mod walk;
pub mod journey;
pub mod score;
mod grpc;

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use axum::routing::{get, post};
use axum::Router;
use tokio::sync::RwLock;
use tracing::info;

use crate::graph::alerts::AlertIndex;
use crate::graph::{
    live::LiveDelays,
    loader::{load, refresh_key, LoadOptions},
    reliability::ReliabilityCache,
    Graph,
};

#[derive(Clone)]
pub struct AppState {
    pub pg: sqlx::PgPool,
    pub redis: redis::aio::ConnectionManager,
    pub ctx_loader: Arc<context::loader::CtxLoader>,
    pub internal_token: String,
    pub started_at: Instant,
    pub graph: Arc<RwLock<Graph>>,
    pub graph_loaded: Arc<AtomicBool>,
    pub weather: graph::weather::WeatherCache,
    /// Layer 10 — live delays from Redis, refreshed every 30s.
    pub live: Arc<RwLock<Arc<LiveDelays>>>,
    /// Layer 11 — service alerts, refreshed every 30s.
    pub alerts: Arc<RwLock<Arc<AlertIndex>>>,
    /// Layer 8 — reliability scores from `stats.route_reliability`.
    pub reliability: Arc<RwLock<ReliabilityCache>>,
    /// Layer 2 — OSM walking graph for real pedestrian routing.
    pub walk: Arc<std::sync::RwLock<Arc<crate::graph::walk::WalkGraph>>>,
    /// Static data packs per agency, rebuilt with the graph.
    pub packs: packs::SharedPacks,
}

/// Hash of the ordered stop IDs. WalkGraph snaps stops by index once at
/// startup, so any change in stop order or membership makes it stale.
impl AppState {
    /// The walking graph in use. Stable while a graph read lock is held.
    pub fn walk(&self) -> Arc<crate::graph::walk::WalkGraph> {
        self.walk.read().unwrap().clone()
    }
}

/// The snapshot folder that "current" points to right now.
fn resolve_walk_dir(dir: &str) -> std::path::PathBuf {
    let root = std::path::PathBuf::from(dir);
    let current = root.join("current");
    let path = if current.exists() { current } else { root };
    path.canonicalize().unwrap_or(path)
}

fn stops_signature(stops: &[crate::graph::types::Stop]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for s in stops {
        s.stop_id.hash(&mut h);
        s.lat.to_bits().hash(&mut h);
        s.lon.to_bits().hash(&mut h);
    }
    h.finish()
}

/// true: if a refresh loop ever ends (a panic), stop the process so that
/// Docker restarts it, instead of serving stale data.
const EXIT_IF_REFRESH_DIES: bool = true;

fn watched<F>(name: &'static str, task: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let handle = tokio::spawn(task);
    tokio::spawn(async move {
        let result = handle.await;
        tracing::error!(task = name, err = ?result.err(), "background task ended");
        if EXIT_IF_REFRESH_DIES {
            std::process::exit(1);
        }
    });
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("projectt_router=info")),
        )
        .init();

    let cfg = config::Config::load()?;

    // ──────────────────────────────────────────────────────────────
    // Layer 0 — infrastructure
    // ──────────────────────────────────────────────────────────────
    let pg = db::pg::new_pool(&cfg.pgdsn).await?;
    info!("postgres reachable");

    let redis = db::redis::new_client(&cfg.redis_url).await?;
    info!("redis reachable");

    // ──────────────────────────────────────────────────────────────
    // Layer 1 — graph (synchronous, must succeed)
    // ──────────────────────────────────────────────────────────────
    let (graph, first_key) = load(&pg, LoadOptions::default()).await?;
    info!(
        duration_ms = graph.load_duration_ms,
        stops = graph.stops.len(),
        routes = graph.routes.len(),
        trips = graph.trips.len(),
        departures = graph.departures_flat.len(),
        patterns = graph.patterns.len(),
        station_nodes = graph.station_nodes.len(),
        pathway_edges = graph.pathway_edges.len(),
        horizon_days = graph.horizon_days,
        "graph loaded"
    );

    // Signature of the stop list the walk graph is built against.
    // Must be computed before `graph` is moved into the RwLock below.
    let stops_sig = stops_signature(&graph.stops);

    // ──────────────────────────────────────────────────────────────
    // Layer 1c — OSM Walk Graph (synchronous, fatal if missing)
    // ──────────────────────────────────────────────────────────────
    let stops_coords: Vec<(f64, f64)> = graph.stops.iter().map(|s| (s.lat, s.lon)).collect();
    let walkgraph_dir =
        std::env::var("WALKGRAPH_DIR").unwrap_or_else(|_| "/data/walkgraph".to_string());

    info!(dir = %walkgraph_dir, "loading OSM walk graph");
    let t_walk = Instant::now();
    let walk_path = resolve_walk_dir(&walkgraph_dir);
    let walk_graph = Arc::new(crate::graph::walk::WalkGraph::load(&walk_path, &stops_coords));
    info!(ms = t_walk.elapsed().as_millis() as u64, "OSM walk graph loaded");

    // Warm the per-thread search buffers so the first request doesn't pay
    // for allocation. Runs on every rayon worker thread.
    {
        let w = walk_graph.clone();
        let t0 = Instant::now();
        tokio::task::spawn_blocking(move || {
            w.warm_scratch();
        })
        .await
        .ok();
        info!(ms = t0.elapsed().as_millis() as u64, "walk graph warmed");
    }

    // ──────────────────────────────────────────────────────────────
    // Layer 1d — weather (synchronous, non-fatal)
    // ──────────────────────────────────────────────────────────────
    let weather_cache: graph::weather::WeatherCache = Arc::new(RwLock::new(HashMap::new()));
    match graph::weather::refresh(&pg, &weather_cache).await {
        Ok(n) => info!(count = n, "weather loaded"),
        Err(e) => tracing::warn!(err = %e, "weather load failed (non-fatal)"),
    }

    // ──────────────────────────────────────────────────────────────
    // Layer 8 — reliability scores (synchronous, non-fatal)
    // ──────────────────────────────────────────────────────────────
    let reliability_cache = Arc::new(RwLock::new(ReliabilityCache::empty()));
    match graph::reliability::load(&pg).await {
        Ok(loaded) => {
            info!(rows = loaded.row_count, "reliability loaded");
            *reliability_cache.write().await = loaded;
        }
        Err(e) => tracing::warn!(err = %e, "reliability load failed (non-fatal)"),
    }

    // ──────────────────────────────────────────────────────────────
    // Layer 10 — live delays cache (populated after state build)
    // ──────────────────────────────────────────────────────────────
    let live_cache = Arc::new(RwLock::new(Arc::new(LiveDelays::empty())));

    // ──────────────────────────────────────────────────────────────
    // Layer 11 — service alerts cache (populated after state build)
    // ──────────────────────────────────────────────────────────────
    let alerts_cache = Arc::new(RwLock::new(Arc::new(AlertIndex::empty())));

    // ──────────────────────────────────────────────────────────────
    // Build shared state
    // ──────────────────────────────────────────────────────────────
    let ctx_loader = Arc::new(context::loader::CtxLoader::new(pg.clone(), redis.clone()));
    let first_packs = packs::build(&pg, &graph).await.unwrap_or_else(|e| {
        tracing::error!(err = %e, "pack build failed (non-fatal)");
        Default::default()
    });
    let packs_lock: packs::SharedPacks = Arc::new(RwLock::new(Arc::new(first_packs)));
    let graph_lock = Arc::new(RwLock::new(graph));
    let graph_loaded = Arc::new(AtomicBool::new(true));

    // First live load — populate cache before router ready.
    {
        let g = graph_lock.read().await;
        match graph::live::load(&redis, &g).await {
            Ok(loaded) => {
                info!(rows = loaded.row_count, "live delays loaded");
                *live_cache.write().await = Arc::new(loaded);
            }
            Err(e) => tracing::warn!(err = %e, "live load failed (non-fatal)"),
        }
        match graph::alerts::load(&redis, &g).await {
            Ok(a) => *alerts_cache.write().await = Arc::new(a),
            Err(e) => tracing::warn!(err = %e, "alerts load failed (non-fatal)"),
        }
    }

    // ──────────────────────────────────────────────────────────────
    // Build AppState
    // ──────────────────────────────────────────────────────────────
    let walk_lock = Arc::new(std::sync::RwLock::new(walk_graph));
    let state = AppState {
        pg,
        redis,
        ctx_loader,
        internal_token: cfg.internal_token,
        started_at: Instant::now(),
        graph: graph_lock.clone(),
        graph_loaded: graph_loaded.clone(),
        weather: weather_cache.clone(),
        live: live_cache.clone(),
        alerts: alerts_cache.clone(),
        reliability: reliability_cache.clone(),
        walk: walk_lock.clone(),
        packs: packs_lock.clone(),
    };

    // ──────────────────────────────────────────────────────────────
    // Start gRPC server for the Node.js API Gateway
    // ──────────────────────────────────────────────────────────────
    let grpc_state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = grpc::start_grpc_server(grpc_state).await {
            tracing::error!("gRPC server failed: {}", e);
        }
    });

    // Print the DB snapshot once at startup (Layer 0 verification aid)
    http::debug::print_snapshot(&state).await;

    // ──────────────────────────────────────────────────────────────
    // Background: graph refresh every 15 minutes
    // ──────────────────────────────────────────────────────────────
    {
        let pg_clone = state.pg.clone();
        let graph_lock_clone = graph_lock.clone();
        let packs_clone = packs_lock.clone();
        let walk_swap = walk_lock.clone();
        let mut last_key = first_key;
        let redis_clone = state.redis.clone();
        let live_swap = live_cache.clone();
        let alerts_swap = alerts_cache.clone();
        let walk_dir = walkgraph_dir.clone();
        let mut walk_path = walk_path.clone();
        let mut stops_sig = stops_sig;
        watched("graph", async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(900));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match refresh_key(&pg_clone).await {
                    Ok(k) if k == last_key && resolve_walk_dir(&walk_dir) == walk_path => {
                        info!("graph unchanged, refresh skipped");
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(err = %format!("{e:#}"), "refresh check failed");
                        continue;
                    }
                }
                info!("graph refresh starting");
                match load(&pg_clone, LoadOptions::default()).await {
                    Ok((new_graph, new_key)) => {
                        let new_sig = stops_signature(&new_graph.stops);
                        let new_path = resolve_walk_dir(&walk_dir);
                        let mut new_walk = None;
                        if new_sig != stops_sig || new_path != walk_path {
                            let coords: Vec<(f64, f64)> =
                                new_graph.stops.iter().map(|s| (s.lat, s.lon)).collect();
                            let path = new_path.clone();
                            let task = tokio::task::spawn_blocking(move || {
                                let w = Arc::new(crate::graph::walk::WalkGraph::load(&path, &coords));
                                w.warm_scratch();
                                w
                            });
                            match task.await {
                                Ok(w) => new_walk = Some(w),
                                Err(e) => {
                                    tracing::error!(err = %e, "walk graph reload failed, keeping old one");
                                    if new_sig != stops_sig {
                                        continue;
                                    }
                                }
                            }
                        }
                        let duration_ms = new_graph.load_duration_ms;
                        let departures = new_graph.departures_flat.len();
                        // Built before the swap, so no lock is held meanwhile.
                        let new_packs = match packs::build(&pg_clone, &new_graph).await {
                            Ok(p) => Arc::new(p),
                            Err(e) => {
                                tracing::error!(err = %e, "pack build failed, keeping previous generation");
                                continue;
                            }
                        };
                        let new_live = graph::live::load(&redis_clone, &new_graph).await;
                        let new_alerts = graph::alerts::load(&redis_clone, &new_graph).await;
                        let t_wait = Instant::now();
                        let mut guard = graph_lock_clone.write().await;
                        let wait_ms = t_wait.elapsed().as_millis() as u64;
                        let t_swap = Instant::now();
                        let old = std::mem::replace(&mut *guard, new_graph);
                        let old_walk = new_walk.map(|w| {
                            walk_path = new_path;
                            stops_sig = new_sig;
                            std::mem::replace(&mut *walk_swap.write().unwrap(), w)
                        });
                        // Lock order is graph, then packs.
                        let old_packs = std::mem::replace(&mut *packs_clone.write().await, new_packs);
                        if let Ok(v) = new_live {
                            *live_swap.write().await = Arc::new(v);
                        }
                        if let Ok(v) = new_alerts {
                            *alerts_swap.write().await = Arc::new(v);
                        }
                        last_key = new_key;
                        drop(guard);
                        if old_walk.is_some() {
                            info!(dir = %walk_path.display(), "walk graph swapped");
                        }
                        drop(old_walk);
                        let swap_ms = t_swap.elapsed().as_millis() as u64;
                        info!(duration_ms, departures, wait_ms, swap_ms, "graph refreshed");
                        drop(old); // slow, so done with no lock held
                        drop(old_packs);
                    }
                    Err(e) => tracing::error!(err = %e, "graph refresh failed"),
                }
            }
        });
    }

    // ──────────────────────────────────────────────────────────────
    // Background: weather refresh every 10 minutes
    // ──────────────────────────────────────────────────────────────
    {
        let pg_clone = state.pg.clone();
        let weather_clone = state.weather.clone();
        watched("weather", async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(600));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(e) = graph::weather::refresh(&pg_clone, &weather_clone).await {
                    tracing::error!(err = %e, "weather refresh failed");
                }
            }
        });
    }

    // ──────────────────────────────────────────────────────────────
    // Background: reliability refresh every 30 minutes
    // ──────────────────────────────────────────────────────────────
    {
        let pg_clone = state.pg.clone();
        let rel_clone = state.reliability.clone();
        watched("reliability", async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1800));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match graph::reliability::load(&pg_clone).await {
                    Ok(loaded) => {
                        let rows = loaded.row_count;
                        *rel_clone.write().await = loaded;
                        tracing::debug!(rows, "reliability refreshed");
                    }
                    Err(e) => tracing::warn!(err = %e, "reliability refresh failed"),
                }
            }
        });
    }

    // ──────────────────────────────────────────────────────────────
    // Background: live delays + alerts refresh every 30 seconds
    // (Layer 10 / Layer 11)
    // ──────────────────────────────────────────────────────────────
    {
        let redis_clone = state.redis.clone();
        let live_clone = state.live.clone();
        let alerts_clone = state.alerts.clone();
        let graph_lock_clone = graph_lock.clone();
        watched("live", async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let result = {
                    let g = graph_lock_clone.read().await;
                    graph::live::load(&redis_clone, &g).await
                };
                match result {
                    Ok(loaded) => {
                        let rows = loaded.row_count;
                        let old = std::mem::replace(&mut *live_clone.write().await, Arc::new(loaded));
                        drop(old);
                        tracing::debug!(rows, "live delays refreshed");
                    }
                    Err(e) => tracing::warn!(err = %e, "live refresh failed"),
                }
                let a = {
                    let g = graph_lock_clone.read().await;
                    graph::alerts::load(&redis_clone, &g).await
                };
                match a {
                    Ok(a) => *alerts_clone.write().await = Arc::new(a),
                    Err(e) => tracing::warn!(err = %e, "alerts refresh failed"),
                }
            }
        });
    }

    // ──────────────────────────────────────────────────────────────
    // HTTP server
    // ──────────────────────────────────────────────────────────────
    let app = Router::new()
        .route("/health", get(http::handlers::health))
        .route("/graph/status", get(http::handlers::graph_status))
        .route("/debug/data", get(http::debug::data_snapshot))
        .route("/debug/nearest", get(http::handlers::nearest))
        .route("/debug/walk", get(http::handlers::walk))
        .route("/debug/gates", get(http::handlers::gates))
        .route("/plan", post(http::handlers::plan))
        .route("/packs/check", post(packs::check))
        .route("/packs/:agency/:version", get(packs::download))
        .route("/debug/raptor", get(http::handlers::raptor))
        .with_state(state);

    let addr = format!("0.0.0.0:{}", cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(%addr, "router ready");
    axum::serve(listener, app).await?;
    Ok(())
}