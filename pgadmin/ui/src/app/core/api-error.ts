import { HttpErrorResponse } from '@angular/common/http';
import { ApiErrorBody } from './models';

/** Turns an HttpClient failure into a short message suitable for the UI. */
export function apiErrorMessage(error: unknown): string {
  if (error instanceof HttpErrorResponse) {
    const body: unknown = error.error;
    if (isApiErrorBody(body)) {
      return body.error;
    }
    if (error.status === 0) {
      return 'Cannot reach the Rusty PostgreSQL server. Is it running on port 5051?';
    }
    return `${error.status} ${error.statusText}`.trim();
  }
  return error instanceof Error ? error.message : 'Unexpected error';
}

function isApiErrorBody(value: unknown): value is ApiErrorBody {
  return (
    typeof value === 'object' &&
    value !== null &&
    'error' in value &&
    typeof (value as { error?: unknown }).error === 'string'
  );
}
