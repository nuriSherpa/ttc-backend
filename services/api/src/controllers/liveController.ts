import { FastifyReply, FastifyRequest } from 'fastify';
import { getLiveDelays } from '../grpc/raptor';

export const handleLive = async (req: FastifyRequest, reply: FastifyReply) => {
  const body = req.body as any;

  try {
    const delays = await getLiveDelays({ trip_ids: body.trip_ids });
    return reply.send(delays);
  } catch (err: any) {
    req.log.error(err);
    return reply.status(503).send({ error: 'Live delays engine failed', details: err.message });
  }
};
