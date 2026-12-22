import { HttpErrorResponse } from '@angular/common/http';
import { ApiErrorBody, QueryError } from './models';

/** Normalizes an HttpClient failure into a message plus SQLSTATE metadata. */
export function toQueryError(error: unknown): QueryError {
  if (error instanceof HttpErrorResponse) {
    const body: unknown = error.error;
    if (isApiErrorBody(body)) {
      return {
        message: body.error,
        status: typeof body.status === 'number' ? body.status : error.status,
        sqlstate: typeof body.sqlstate === 'string' ? body.sqlstate : undefined,
      };
    }
    if (error.status === 0) {
      return {
        message: 'Cannot reach the Rusty PostgreSQL server. Is it running on port 5051?',
      };
    }
    return { message: `${error.status} ${error.statusText}`.trim(), status: error.status };
  }
  if (error instanceof Error) {
    return { message: error.message };
  }
  return { message: 'Unexpected error' };
}

/** Short single-line message for inline text and toasts. */
export function apiErrorMessage(error: unknown): string {
  const normalized = toQueryError(error);
  return normalized.sqlstate
    ? `${normalized.message} (SQLSTATE ${normalized.sqlstate})`
    : normalized.message;
}

function isApiErrorBody(value: unknown): value is ApiErrorBody {
  return (
    typeof value === 'object' &&
    value !== null &&
    'error' in value &&
    typeof (value as { error?: unknown }).error === 'string'
  );
}
