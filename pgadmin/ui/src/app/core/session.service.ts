import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { apiErrorMessage } from './api-error';
import { AdminUser, Credentials, UserRole } from './models';

/** Holds the in-memory session state for the SPA. */
@Injectable({ providedIn: 'root' })
export class SessionService {
  private readonly api = inject(ApiService);

  readonly authenticated = signal(false);
  readonly user = signal<AdminUser | null>(null);
  readonly username = signal('');
  readonly busy = signal(false);
  readonly error = signal<string | null>(null);

  readonly role = computed<UserRole>(() => this.user()?.role ?? 'viewer');
  readonly isAdmin = computed(() => this.role() === 'admin');
  readonly userId = computed(() => this.user()?.id ?? null);

  login(credentials: Credentials): void {
    this.busy.set(true);
    this.error.set(null);
    this.api.login(credentials).subscribe({
      next: (session) => {
        this.authenticated.set(true);
        this.applyUser(session.user);
        this.busy.set(false);
      },
      error: (error: unknown) => {
        this.error.set(apiErrorMessage(error));
        this.busy.set(false);
      },
    });
  }

  /** Refreshes local identity after an admin renames, re-roles or disables a user. */
  applyUser(user: AdminUser): void {
    this.user.set(user);
    this.username.set(user.name);
  }

  logout(): void {
    this.api.logout().subscribe({
      next: () => this.clear(),
      // The local session is dropped even if the server cannot be reached.
      error: () => this.clear(),
    });
  }

  clear(): void {
    this.authenticated.set(false);
    this.user.set(null);
    this.username.set('');
    this.error.set(null);
  }
}
