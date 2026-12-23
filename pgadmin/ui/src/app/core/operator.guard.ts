import { inject } from '@angular/core';
import { CanActivateFn, Router } from '@angular/router';
import { SessionService } from './session.service';
import { ToastService } from './toast.service';

/** Restricts a route to operators and administrators. */
export const operatorGuard: CanActivateFn = () => {
  const session = inject(SessionService);
  const router = inject(Router);
  const toast = inject(ToastService);

  if (!session.authenticated()) {
    return router.createUrlTree(['/login']);
  }
  if (session.role() === 'viewer') {
    toast.show('Operator access is required for that page', 'error');
    return router.createUrlTree(['/dashboard']);
  }
  return true;
};
