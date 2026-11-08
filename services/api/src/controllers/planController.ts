import { FastifyReply, FastifyRequest } from 'fastify';
import { planJourney } from '../grpc/raptor';

export const handlePlan = async (req: FastifyRequest, reply: FastifyReply) => {
  const body = req.body as any;

  // 1. Fastify already validated the body via Schema
  const grpcRequest = {
    origin_lat: body.origin.lat,
    origin_lon: body.origin.lon,
    dest_lat: body.destination.lat,
    dest_lon: body.destination.lon,
    depart_at: body.depart_at || new Date().toISOString(),
    wheelchair_accessible: body.wheelchair_accessible || false,
  };

  try {
    // 2. Call Rust engine via gRPC
    const journey = await planJourney(grpcRequest);
    return reply.send(journey);
  } catch (err: any) {
    req.log.error(err);
    if (err.code === 5) {
      return reply.code(404).send({ error: 'No route found for this trip' });
    }
    return reply.status(503).send({ error: 'Routing engine failed' });
  }
};
