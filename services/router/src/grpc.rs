use std::collections::HashSet;

use serde_json::json;
use tonic::{Request, Response, Status};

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

#[tonic::async_trait]
impl RaptorService for RaptorGrpcService {
    async fn plan_journey(
        &self,
        request: Request<PlanRequest>,
    ) -> Result<Response<PlanResponse>, Status> {
        let req = request.into_inner();

        let depart_at = chrono::DateTime::parse_from_rfc3339(&req.depart_at)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());

        let origin = LatLon {
            lat: req.origin_lat,
            lon: req.origin_lon,
        };
        let destination = LatLon {
            lat: req.dest_lat,
            lon: req.dest_lon,
        };

        let plan = crate::http::handlers::plan_core(
            &self.state,
            None,
            PlanFilters::default(),
            origin,
            destination,
            TimeMode::LeaveAt,
            depart_at,
        )
        .await
        .map_err(|e| {
            use axum::response::IntoResponse;
            let http = e.into_response().status();
            if http.is_client_error() {
                Status::invalid_argument(format!("plan rejected (HTTP {})", http.as_u16()))
            } else {
                Status::internal(format!("plan failed (HTTP {})", http.as_u16()))
            }
        })?;

        let journey_json = serde_json::to_string(&plan)
            .map_err(|e| Status::internal(format!("serialize failed: {e}")))?;

        Ok(Response::new(PlanResponse { journey_json }))
    }

    async fn get_live_delays(
        &self,
        request: Request<LiveRequest>,
    ) -> Result<Response<LiveResponse>, Status> {
        let req = request.into_inner();

        // One pass over the live map, then release the lock.
        let active: HashSet<_> = {
            let live = self.state.live.read().await;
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