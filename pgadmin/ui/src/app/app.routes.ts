import { Routes } from '@angular/router';
import { authGuard } from './core/auth.guard';

export const routes: Routes = [
  { path: '', pathMatch: 'full', redirectTo: 'dashboard' },
  {
    path: 'login',
    loadComponent: () => import('./pages/login/login').then((m) => m.Login),
  },
  {
    path: 'dashboard',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/dashboard/dashboard').then((m) => m.Dashboard),
  },
  {
    path: 'workbench',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/workbench/workbench').then((m) => m.Workbench),
  },
  {
    path: 'profiles',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/profiles/profiles').then((m) => m.Profiles),
  },
  {
    path: '**',
    loadComponent: () => import('./pages/not-found/not-found').then((m) => m.NotFound),
  },
];
