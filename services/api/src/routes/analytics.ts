import { FastifyInstance } from 'fastify';
import { handleDelays } from '../controllers/analyticsController';

export default async function analyticsRoutes(fastify: FastifyInstance) {
  fastify.get('/analytics/delays', handleDelays);
}
