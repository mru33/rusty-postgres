import { HttpErrorResponse, HttpInterceptorFn } from '@angular/common/http';
import { inject } from '@angular/core';
import { Router } from '@angular/router';
import { catchError, throwError } from 'rxjs';
import { SessionService } from './session.service';
import { ToastService } from './toast.service';

/**
 * Turns authentication/authorization failures into a toast and a redirect.
 * Login failures are left to the login form.
 */
export const authErrorInterceptor: HttpInterceptorFn = (request, next) => {
  const session = inject(SessionService);
  const router = inject(Router);
  const toast = inject(ToastService);

  return next(request).pipe(
    catchError((error: unknown) => {
      if (error instanceof HttpErrorResponse) {
        const isLogin = request.method === 'POST' && request.url.endsWith('/api/session');
        if (error.status === 401 && !isLogin) {
          session.clear();
          toast.show('Your session expired. Please sign in again.', 'error');
          void router.navigateByUrl('/login');
        } else if (error.status === 403) {
          toast.show('Access denied for this action.', 'error');
          void router.navigateByUrl('/dashboard');
        }
      }
      return throwError(() => error);
    }),
  );
};
