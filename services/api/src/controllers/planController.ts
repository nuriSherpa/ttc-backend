import { FastifyReply, FastifyRequest } from 'fastify';
import { planJourney } from '../grpc/raptor';
import { randomUUID } from 'node:crypto';
import { getRedis } from '../lib/redis';

export const handlePlan = async (req: FastifyRequest, reply: FastifyReply) => {
  const body = req.body as any;

  const p = body.preferences ?? {};
  const grpcRequest = {
    origin_lat: body.origin.lat,
    origin_lon: body.origin.lon,
    dest_lat: body.destination.lat,
    dest_lon: body.destination.lon,
    depart_at: body.arrive_at ? '' : body.depart_at || new Date().toISOString(),
    arrive_at: body.arrive_at || '',
    user_id: body.user_id || '',
    preset: body.preset || '',
    wheelchair_accessible: !!(p.wheelchair_accessible ?? body.wheelchair_accessible),
    avoid_stairs: !!p.avoid_stairs,
    max_walk_m: p.max_walk_m, // undefined = unset
    max_transfers: p.max_transfers,
    prefer_subway: !!p.prefer_subway,
    transfer_sensitivity: p.transfer_sensitivity || '',
    avoid_crowding: !!p.avoid_crowding,
    minimize_wait: !!p.minimize_wait,
    packs: body.packs || {},
  };
  try {
    // 2. Call Rust engine via gRPC
    const tripId = randomUUID(); // one ID for this plan request
    const t0 = performance.now();
    const plan: any = await planJourney(grpcRequest);
    const engineMs = Math.round(performance.now() - t0);

    plan.trip_id = tripId;
    const options = [plan.recommended, ...(plan.alternatives ?? [])].filter(Boolean);
    options.forEach((o: any, i: number) => {
      o.option_id = `${tripId}:${i}`;
    });

    // one Redis key holds all options; TTL = trip end + 15 min, clamped to 30 min..3 h
    const first = options[0]?.journey?.arrive_at;
    const secs = first ? Math.round((Date.parse(first) - Date.now()) / 1000) + 900 : 3600;
    const ttl = Math.min(Math.max(secs, 1800), 3 * 3600);
    await getRedis().set(
      `trip:${tripId}`,
      JSON.stringify({ request: grpcRequest, plan, at: Date.now() }),
      'EX',
      ttl,
    );

    reply.header('Server-Timing', `engine;dur=${engineMs}`);
    return reply.send(plan);
  } catch (err: any) {
    req.log.error(err);
    if (err.code === 5) {
      return reply.code(404).send({ error: 'No route found for this trip' });
    }
    return reply.status(503).send({ error: 'Routing engine failed' });
  }
};
