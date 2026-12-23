import { Routes } from '@angular/router';
import { authGuard } from './core/auth.guard';
import { adminGuard } from './core/admin.guard';
import { operatorGuard } from './core/operator.guard';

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
    path: 'erd',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/erd/erd').then((m) => m.Erd),
  },
  {
    path: 'backup',
    canActivate: [authGuard, operatorGuard],
    loadComponent: () => import('./pages/backup/backup').then((m) => m.Backup),
  },
  {
    path: 'restore',
    canActivate: [authGuard, adminGuard],
    loadComponent: () => import('./pages/restore/restore').then((m) => m.Restore),
  },
  {
    path: 'jobs',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/jobs/jobs').then((m) => m.Jobs),
  },
  {
    path: 'activity',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/activity/activity').then((m) => m.Activity),
  },
  {
    path: 'settings',
    canActivate: [authGuard],
    loadComponent: () => import('./pages/settings/settings').then((m) => m.Settings),
  },
  {
    path: 'users',
    canActivate: [authGuard, adminGuard],
    loadComponent: () => import('./pages/users/users').then((m) => m.Users),
  },
  {
    path: 'audit',
    canActivate: [authGuard, adminGuard],
    loadComponent: () => import('./pages/audit/audit').then((m) => m.Audit),
  },
  {
    path: '**',
    loadComponent: () => import('./pages/not-found/not-found').then((m) => m.NotFound),
  },
];
