import { Component, computed, inject, signal } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import {
  NavigationEnd,
  Router,
  RouterLink,
  RouterLinkActive,
  RouterOutlet,
} from '@angular/router';
import { filter } from 'rxjs';
import { SessionService } from './core/session.service';
import { ToastService } from './core/toast.service';
import { SettingsStore } from './core/settings.store';
import { ToastHost } from './components/toast-host/toast-host';

interface Crumb {
  label: string;
  url: string;
}

const ROUTE_LABELS: Readonly<Record<string, string>> = {
  dashboard: 'Dashboard',
  workbench: 'Query tool',
  erd: 'ER diagram',
  backup: 'Backup',
  restore: 'Restore',
  jobs: 'Jobs',
  activity: 'Server activity',
  profiles: 'Connections',
  settings: 'Settings',
  users: 'Users',
  audit: 'Audit log',
  login: 'Sign in',
};

@Component({
  selector: 'app-root',
  imports: [RouterOutlet, RouterLink, RouterLinkActive, ToastHost],
  templateUrl: './app.html',
  styleUrl: './app.css',
})
export class App {
  protected readonly session = inject(SessionService);
  protected readonly settings = inject(SettingsStore);
  private readonly router = inject(Router);
  private readonly toast = inject(ToastService);

  protected readonly sidebarOpen = signal(false);
  protected readonly url = signal(this.router.url);
  protected readonly crumbs = computed(() => crumbsFor(this.url()));

  constructor() {
    this.router.events
      .pipe(
        filter((event) => event instanceof NavigationEnd),
        takeUntilDestroyed(),
      )
      .subscribe((event) => {
        this.url.set((event as NavigationEnd).urlAfterRedirects);
        this.sidebarOpen.set(false);
      });
  }

  protected toggleSidebar(): void {
    this.sidebarOpen.update((open) => !open);
  }

  protected toggleTheme(): void {
    this.settings.setTheme(this.settings.theme() === 'dark' ? 'light' : 'dark');
  }

  protected signOut(): void {
    this.session.logout();
    this.toast.show('Signed out', 'info');
    void this.router.navigateByUrl('/login');
  }
}

function crumbsFor(url: string): Crumb[] {
  const segments = url.split(/[?#]/)[0].split('/').filter(Boolean);
  if (segments.length === 0) {
    return [{ label: 'Home', url: '/dashboard' }];
  }

  const crumbs: Crumb[] = [{ label: 'Home', url: '/dashboard' }];
  segments.forEach((segment, index) => {
    crumbs.push({
      label: ROUTE_LABELS[segment] ?? humanize(segment),
      url: `/${segments.slice(0, index + 1).join('/')}`,
    });
  });
  return crumbs;
}

function humanize(segment: string): string {
  const text = segment.replace(/-/g, ' ');
  return text.charAt(0).toUpperCase() + text.slice(1);
}
