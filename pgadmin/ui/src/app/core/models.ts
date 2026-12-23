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
  /** Optional fields; the current server may not report all of them. */
  connections?: number;
  running_queries?: number;
  sessions?: number;
  last_error?: string | null;
}

export interface Credentials {
  username: string;
  password: string;
}

export type UserRole = 'admin' | 'operator' | 'viewer';

export interface AdminUser {
  id: number;
  name: string;
  role: UserRole;
  enabled: boolean;
  created_at: number;
}

export interface SessionResponse {
  authenticated: boolean;
  csrf_token: string;
  expires_in: number;
  user: AdminUser;
}

export interface UsersResponse {
  users: AdminUser[];
}

export interface CreateUserRequest {
  name: string;
  password: string;
  role: UserRole;
  enabled: boolean;
}

export interface AuditEntry {
  id: number;
  at: number;
  actor_id: number | null;
  actor_name: string | null;
  action: string;
  target: string | null;
  outcome: string;
  detail: string | null;
}

export interface AuditPage {
  entries: AuditEntry[];
  total: number;
  offset: number;
  limit: number;
}

export type ArchiveFormat = 'plain' | 'custom' | 'tar' | 'directory';

export interface BackupRequest {
  format: ArchiveFormat;
  schema_only: boolean;
  data_only: boolean;
  tables: string[];
}

export type JobKind = 'backup' | 'restore';
export type JobStatus = 'queued' | 'running' | 'done' | 'failed' | 'cancelled';

export interface Job {
  id: string;
  kind: JobKind;
  user_id: number;
  profile_id: number;
  status: JobStatus;
  bytes: number;
  total_bytes: number | null;
  percent: number | null;
  error: string | null;
  sqlstate: string | null;
  created_at: number;
  updated_at: number;
}

export interface JobsResponse {
  jobs: Job[];
}

export interface RestorePreview {
  format: string;
  objects: string[];
}

export interface RestoreResponse {
  job: Job;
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
  owner_id?: number;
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

/** Form payload for creating (id null) or editing a profile. */
export interface ProfileDraft extends NewProfile {
  id: number | null;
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

/** Normalized API failure used by stores and error panels. */
export interface QueryError {
  message: string;
  status?: number;
  sqlstate?: string;
}

export type CatalogNodeKind = 'database' | 'schema' | 'table' | 'view' | 'function';

/** One entry in the flat catalog tree. Children are found by parentId. */
export interface CatalogNode {
  id: string;
  kind: CatalogNodeKind;
  label: string;
  detail?: string;
  database: string;
  schema?: string;
  parentId: string | null;
  depth: number;
  hasChildren: boolean;
  expanded: boolean;
  loading: boolean;
  loaded: boolean;
}

/** Editor context derived from the object browser selection. */
export interface QueryContext {
  database: string;
  schema?: string;
  object?: string;
}

export interface QueryTab {
  id: string;
  title: string;
  sql: string;
  context: QueryContext | null;
  result: QueryResult | null;
  error: QueryError | null;
  running: boolean;
  requestId: string | null;
  cancelling: boolean;
}

export interface ConnectionTestResult {
  ok: boolean;
  server_version?: string;
  error?: string;
  sqlstate?: string;
}

export interface CancelResponse {
  cancelled: boolean;
}

export interface QueryHistoryEntry {
  id: string;
  sql: string;
  at: number;
  ok: boolean;
  command?: string;
  elapsedMs?: number;
  error?: string;
  sqlstate?: string;
}
