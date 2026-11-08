import { FastifyInstance } from 'fastify';
import { handlePlan } from '../controllers/planController';

export default async function planRoutes(fastify: FastifyInstance) {
  fastify.post(
    '/plan',
    {
      schema: {
        body: {
          type: 'object',
          required: ['origin', 'destination'],
          properties: {
            origin: {
              type: 'object',
              required: ['lat', 'lon'],
              properties: { lat: { type: 'number' }, lon: { type: 'number' } },
            },
            destination: {
              type: 'object',
              required: ['lat', 'lon'],
              properties: { lat: { type: 'number' }, lon: { type: 'number' } },
            },
            depart_at: { type: 'string', format: 'date-time' },
          },
        },
      },
    },
    handlePlan,
  );
}
