import Fastify from 'fastify';
import planRoutes from './routes/plan';
import liveRoutes from './routes/live';

const app = Fastify({
  logger: true, // Built-in Pino logger
  disableRequestLogging: true, // Turn off if you want ultra-fast logs
});

// Register routes
app.register(planRoutes);
app.register(liveRoutes);

// Health check for Docker/Kubernetes
app.get('/health', async () => ({ status: 'ok' }));

export default app;
