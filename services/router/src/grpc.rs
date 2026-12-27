use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::json;
use tonic::{Request, Response, Status};
use uuid::Uuid;

pub mod proto {
    tonic::include_proto!("raptor");
}

use proto::raptor_service_server::{RaptorService, RaptorServiceServer};
use proto::{LiveRequest, LiveResponse, PlanRequest, PlanResponse};

use crate::context::loader::{LatLon, PlanFilters};
use crate::score::TimeMode;
use crate::AppState;

#[derive(Clone)]
pub struct RaptorGrpcService {
    pub state: AppState,
}

/// "" -> None, valid RFC3339 -> Some, anything else -> InvalidArgument.
fn parse_ts(s: &str) -> Result<Option<DateTime<Utc>>, Status> {
    if s.is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(s)
        .map(|d| Some(d.with_timezone(&Utc)))
        .map_err(|e| Status::invalid_argument(format!("bad timestamp {s:?}: {e}")))
}

#[tonic::async_trait]
impl RaptorService for RaptorGrpcService {
    async fn plan_journey(
        &self,
        request: Request<PlanRequest>,
    ) -> Result<Response<PlanResponse>, Status> {
        let req = request.into_inner();

        // depart_at XOR arrive_at; neither = leave now
        let (time_mode, anchor) = match (parse_ts(&req.depart_at)?, parse_ts(&req.arrive_at)?) {
            (Some(_), Some(_)) => {
                return Err(Status::invalid_argument("specify depart_at XOR arrive_at"))
            }
            (_, Some(a)) => (TimeMode::ArriveBy, a),
            (Some(d), None) => (TimeMode::LeaveAt, d),
            (None, None) => (TimeMode::LeaveAt, Utc::now()),
        };

        let user_id = if req.user_id.is_empty() {
            None
        } else {
            Some(
                Uuid::parse_str(&req.user_id)
                    .map_err(|_| Status::invalid_argument("bad user_id"))?,
            )
        };

        // Unset / false values stay None so the user's saved prefs and the
        // preset defaults still apply (explicit filters always win in
        // CtxLoader::build).
        let filters = PlanFilters {
            preset: (!req.preset.is_empty()).then(|| req.preset.clone()),
            max_walk_m: req.max_walk_m,
            max_transfers: req.max_transfers.map(|v| v.clamp(0, 10) as i16),
            wheelchair_mode: req.wheelchair_accessible.then_some(true),
            avoid_stairs: req.avoid_stairs.then_some(true),
            prefer_subway: req.prefer_subway.then_some(true),
            transfer_sensitivity: (!req.transfer_sensitivity.is_empty())
                .then(|| req.transfer_sensitivity.clone()),
            avoid_crowding: req.avoid_crowding.then_some(true),
            minimize_wait: req.minimize_wait.then_some(true),
            min_connection_s: None,
        };

        let origin = LatLon {
            lat: req.origin_lat,
            lon: req.origin_lon,
        };
        let destination = LatLon {
            lat: req.dest_lat,
            lon: req.dest_lon,
        };

        let mut plan = crate::http::handlers::plan_core(
            &self.state,
            user_id,
            filters,
            origin,
            destination,
            time_mode,
            anchor,
        )
        .await
        .map_err(|e| {
            use axum::response::IntoResponse;
            let http = e.into_response().status();
            if http.is_client_error() {
                Status::invalid_argument(format!("plan rejected (HTTP {})", http.as_u16()))
            } else if http.as_u16() == 503 {
                Status::unavailable("router is busy, try again")
            } else {
                Status::internal(format!("plan failed (HTTP {})", http.as_u16()))
            }
        })?;

        let __tl = std::time::Instant::now();
        crate::packs::slim(&self.state, &req.packs, &mut plan).await;

        let journey_json = serde_json::to_string(&plan)
            .map_err(|e| Status::internal(format!("serialize failed: {e}")))?;
        crate::http::latency::post_us(__tl.elapsed().as_micros() as u64);
        crate::http::latency::bytes(journey_json.len());

        Ok(Response::new(PlanResponse { journey_json }))
    }

    async fn get_live_delays(
        &self,
        request: Request<LiveRequest>,
    ) -> Result<Response<LiveResponse>, Status> {
        let req = request.into_inner();

        // One pass over the live map, then release the lock.
        let active: HashSet<_> = {
            let live = self.state.live.read().await.clone();
            live.map.keys().map(|&(t_idx, _day, _seq)| t_idx).collect()
        };

        let graph = self.state.graph.read().await;
        let mut delays = serde_json::Map::with_capacity(req.trip_ids.len());

        for tid in req.trip_ids {
            let is_active = graph
                .trip_idx_by_id
                .get(&tid)
                .map_or(false, |idx| active.contains(idx));

            delays.insert(
                tid.clone(),
                json!({
                    "trip_id": tid,
                    "delay_s": 0, // TODO: predicted - scheduled
                    "is_active": is_active
                }),
            );
        }

        Ok(Response::new(LiveResponse {
            delays_json: json!({ "delays": delays }).to_string(),
        }))
    }
}

pub async fn start_grpc_server(state: AppState) -> Result<(), Box<dyn std::error::Error>> {
    let addr = "[::]:50051".parse()?;
    let service = RaptorGrpcService { state };

    println!("gRPC server listening on {}", addr);

    tonic::transport::Server::builder()
        .tcp_nodelay(true)
        .add_service(RaptorServiceServer::new(service))
        .serve(addr)
        .await?;

    Ok(())
}