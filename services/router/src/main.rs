mod config;
mod context;
mod db;
mod gates;
mod graph;
mod http;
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

use crate::graph::{
    live::LiveDelays,
    loader::{load, LoadOptions},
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
    /// Layer 10 — live delays from `rt.stop_eta`, refreshed every 30s.
    pub live: Arc<RwLock<LiveDelays>>,
    /// Layer 8 — reliability scores from `stats.route_reliability`.
    pub reliability: Arc<RwLock<ReliabilityCache>>,
    /// Layer 2 — OSM walking graph for real pedestrian routing.
    pub walk: Arc<crate::graph::walk::WalkGraph>,
}

/// Hash of the ordered stop IDs. WalkGraph snaps stops by index once at
/// startup, so any change in stop order or membership makes it stale.
fn stops_signature(stops: &[crate::graph::types::Stop]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for s in stops {
        s.stop_id.hash(&mut h);
    }
    h.finish()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("ttc_router=info")),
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
    let graph = load(&pg, LoadOptions { horizon_days: 3 }).await?;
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
    let walk_graph = Arc::new(crate::graph::walk::WalkGraph::load(
        &walkgraph_dir,
        &stops_coords,
    ));
    info!(ms = t_walk.elapsed().as_millis() as u64, "OSM walk graph loaded");

    // Warm the per-thread search buffers so the first request doesn't pay
    // for allocation. Runs on every rayon worker thread.
    {
        let w = walk_graph.clone();
        let t0 = Instant::now();
        tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            (0..rayon::current_num_threads()).into_par_iter().for_each(|_| {
                let _ = w.access_routes(
                    43.7,
                    -79.4,
                    &[0, 1, 2, 3],
                    crate::graph::walk::WalkEnv::default(),
                );
            });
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
    let live_cache = Arc::new(RwLock::new(LiveDelays::empty()));

    // ──────────────────────────────────────────────────────────────
    // Build shared state
    // ──────────────────────────────────────────────────────────────
    let ctx_loader = Arc::new(context::loader::CtxLoader::new(pg.clone(), redis.clone()));
    let graph_lock = Arc::new(RwLock::new(graph));
    let graph_loaded = Arc::new(AtomicBool::new(true));

    // First live load — populate cache before router ready.
    {
        let g = graph_lock.read().await;
        match graph::live::load(&pg, &g).await {
            Ok(loaded) => {
                info!(rows = loaded.row_count, "live delays loaded");
                *live_cache.write().await = loaded;
            }
            Err(e) => tracing::warn!(err = %e, "live load failed (non-fatal)"),
        }
    }

    // ──────────────────────────────────────────────────────────────
    // Build AppState
    // ──────────────────────────────────────────────────────────────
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
        reliability: reliability_cache.clone(),
        walk: walk_graph.clone(),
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
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(900));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                info!("graph refresh starting");
                match load(&pg_clone, LoadOptions::default()).await {
                    Ok(new_graph) => {
                        if stops_signature(&new_graph.stops) != stops_sig {
                            tracing::error!(
                                new_stops = new_graph.stops.len(),
                                "stop list changed: walk graph anchors are stale, restart the router"
                            );
                        }
                        let duration_ms = new_graph.load_duration_ms;
                        let departures = new_graph.departures_flat.len();
                        *graph_lock_clone.write().await = new_graph;
                        info!(duration_ms, departures, "graph refreshed");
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
        tokio::spawn(async move {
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
        tokio::spawn(async move {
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
    // Background: live delays refresh every 30 seconds (Layer 10)
    // ──────────────────────────────────────────────────────────────
    {
        let pg_clone = state.pg.clone();
        let live_clone = state.live.clone();
        let graph_lock_clone = graph_lock.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let result = {
                    let g = graph_lock_clone.read().await;
                    graph::live::load(&pg_clone, &g).await
                };
                match result {
                    Ok(loaded) => {
                        let rows = loaded.row_count;
                        *live_clone.write().await = loaded;
                        tracing::debug!(rows, "live delays refreshed");
                    }
                    Err(e) => tracing::warn!(err = %e, "live refresh failed"),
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
        .route("/debug/raptor", get(http::handlers::raptor))
        .with_state(state);

    let addr = format!("0.0.0.0:{}", cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(%addr, "router ready");
    axum::serve(listener, app).await?;
    Ok(())
}