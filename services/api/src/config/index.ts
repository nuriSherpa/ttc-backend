// services/api/src/config/index.ts
import dotenv from 'dotenv';
dotenv.config();

export const config = {
  PORT: parseInt(process.env.PORT || '3000', 10),
  RAPTOR_GRPC_URL: process.env.RAPTOR_GRPC_URL || '127.0.0.1:50051',
};
