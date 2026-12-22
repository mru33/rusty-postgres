import { Injectable, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { apiErrorMessage } from './api-error';
import { Credentials } from './models';

/** Holds the in-memory session state for the SPA. */
@Injectable({ providedIn: 'root' })
export class SessionService {
  private readonly api = inject(ApiService);

  readonly authenticated = signal(false);
  readonly username = signal('');
  readonly busy = signal(false);
  readonly error = signal<string | null>(null);

  login(credentials: Credentials): void {
    this.busy.set(true);
    this.error.set(null);
    this.api.login(credentials).subscribe({
      next: () => {
        this.authenticated.set(true);
        this.username.set(credentials.username);
        this.busy.set(false);
      },
      error: (error: unknown) => {
        this.error.set(apiErrorMessage(error));
        this.busy.set(false);
      },
    });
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
    this.username.set('');
    this.error.set(null);
  }
}
