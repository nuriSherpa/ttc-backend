import { FastifyInstance, FastifyReply } from 'fastify';
import http from 'node:http';

// Forwards the data pack calls to the router's HTTP server. The token stays
// here, so the web app never sees it.
const ROUTER_HTTP_URL = process.env.ROUTER_HTTP_URL || 'http://router:8081';
const INTERNAL_TOKEN = process.env.INTERNAL_TOKEN || '';
const PASS_HEADERS = ['content-type', 'content-encoding', 'content-length', 'cache-control'];

// node:http (not fetch) so the compressed bytes pass through untouched.
function forward(reply: FastifyReply, path: string, body?: string) {
  return new Promise((resolve) => {
    const headers: Record<string, string | number> = { 'X-Internal-Token': INTERNAL_TOKEN };
    if (body !== undefined) {
      headers['content-type'] = 'application/json';
      headers['content-length'] = Buffer.byteLength(body);
    }
    const upstream = http.request(
      new URL(path, ROUTER_HTTP_URL),
      { method: body === undefined ? 'GET' : 'POST', headers, timeout: 30000 },
      (res) => {
        reply.code(res.statusCode ?? 502);
        for (const name of PASS_HEADERS) {
          const value = res.headers[name];
          if (value !== undefined) reply.header(name, value);
        }
        resolve(reply.send(res));
      },
    );
    upstream.on('timeout', () => upstream.destroy(new Error('router timeout')));
    upstream.on('error', (err) => {
      reply.log.error(err);
      if (!reply.sent) resolve(reply.code(503).send({ error: 'Routing engine failed' }));
    });
    upstream.end(body);
  });
}

export default async function packRoutes(fastify: FastifyInstance) {
  fastify.post('/packs/check', (req, reply) =>
    forward(reply, '/packs/check', JSON.stringify(req.body ?? {})),
  );

  fastify.get<{ Params: { agency: string; version: string } }>(
    '/packs/:agency/:version',
    (req, reply) => {
      const { agency, version } = req.params;
      return forward(reply, `/packs/${encodeURIComponent(agency)}/${encodeURIComponent(version)}`);
    },
  );
}
