import { FastifyReply, FastifyRequest } from 'fastify';
import { getRedis } from '../lib/redis';

export const handleDelays = async (req: FastifyRequest, reply: FastifyReply) => {
  try {
    const body = await getRedis().get('analytics:delays');
    if (!body) {
      return reply.code(503).send({ error: 'No recent delay data' });
    }
    reply.header('Cache-Control', 'public, max-age=60');
    return reply.type('application/json').send(body);
  } catch (err) {
    req.log.error(err);
    return reply.code(503).send({ error: 'Analytics unavailable' });
  }
};
