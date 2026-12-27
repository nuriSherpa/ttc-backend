import type { FastifyInstance } from 'fastify';

import { handleLive } from '../controllers/liveController';
import { handleLiveLegs } from '../controllers/liveLegsController';
import { handleLiveAlerts } from '../controllers/alertsController';

export default async function liveRoutes(fastify: FastifyInstance) {
  fastify.post('/journey/live', handleLive);

  fastify.post('/journey/live-legs', handleLiveLegs);

  fastify.post('/journey/alerts', handleLiveAlerts);
}
