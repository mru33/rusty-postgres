export interface Health {
  status: string;
  version: string;
  uptime_seconds: number;
}

export interface Status {
  status: string;
  version: string;
  uptime_seconds: number;
  servers: number;
  database_connected: boolean;
}

export interface Credentials {
  username: string;
  password: string;
}

export interface SessionResponse {
  authenticated: boolean;
  csrf_token: string;
  expires_in: number;
}

export interface ConnectionProfile {
  id: number;
  name: string;
  host: string;
  port: number;
  user: string;
  database: string;
  has_password: boolean;
  read_only: boolean;
}

export interface NewProfile {
  name: string;
  host: string;
  port: number;
  user: string;
  database: string;
  password?: string;
  read_only: boolean;
}

export interface ServersResponse {
  servers: ConnectionProfile[];
}

export interface QueryColumn {
  name: string;
  type_oid: number;
}

export type Cell = string | null;

export interface QueryResult {
  columns: QueryColumn[];
  rows: Cell[][];
  command: string;
  elapsed_ms: number;
}

export interface QueryRequest {
  profile_id: number;
  sql: string;
}

export interface ApiErrorBody {
  error: string;
  status: number;
  sqlstate?: string;
}
