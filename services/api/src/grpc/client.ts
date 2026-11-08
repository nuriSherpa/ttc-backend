import * as grpc from '@grpc/grpc-js';
import * as protoLoader from '@grpc/proto-loader';
import path from 'path';
import { config } from '../config';

const PROTO_PATH = path.join(__dirname, '../../proto/raptor.proto');

const packageDefinition = protoLoader.loadSync(PROTO_PATH, {
  keepCase: true,
  longs: String,
  enums: String,
  defaults: true,
  oneofs: true,
});

const raptorProto = grpc.loadPackageDefinition(packageDefinition) as any;

export const raptorClient = new raptorProto.raptor.RaptorService(
  config.RAPTOR_GRPC_URL,
  grpc.credentials.createInsecure(),
  {
    'grpc.keepalive_time_ms': 60000, // Ping every 60s
    'grpc.keepalive_timeout_ms': 20000, // Wait 20s for ping response
    'grpc.keepalive_permit_without_calls': 1,
    'grpc.max_receive_message_length': 100 * 1024 * 1024, // 100MB (for shapes)
  },
);
