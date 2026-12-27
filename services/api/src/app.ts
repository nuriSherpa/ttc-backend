import Fastify from 'fastify';
import planRoutes from './routes/plan';
import packRoutes from './routes/packs';
import liveRoutes from './routes/live';
import analyticsRoutes from './routes/analytics';

const app = Fastify({
  logger: true, // Built-in Pino logger
  disableRequestLogging: true, // Turn off if you want ultra-fast logs
});

// Register routes
app.register(planRoutes);
app.register(packRoutes);
app.register(liveRoutes);
app.register(analyticsRoutes);

// Health check for Docker/Kubernetes
app.get('/health', async () => ({ status: 'ok' }));

export default app;
