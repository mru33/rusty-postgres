import { Routes } from '@angular/router';
import { authGuard } from './core/auth.guard';

export const routes: Routes = [
  { path: '', pathMatch: 'full', redirectTo: 'workbench' },
  {
    path: 'login',
    loadComponent: () => import('./pages/login/login').then((m) => m.Login),
  },
  {
    path: 'workbench',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/workbench/workbench').then((m) => m.Workbench),
  },
  { path: '**', redirectTo: 'workbench' },
];
