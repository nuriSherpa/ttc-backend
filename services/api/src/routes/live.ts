import { FastifyInstance } from 'fastify';
import { handleLive } from '../controllers/liveController';

export default async function liveRoutes(fastify: FastifyInstance) {
  fastify.post('/journey/live', handleLive);
}
