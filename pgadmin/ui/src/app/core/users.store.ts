import { Injectable, inject, signal } from '@angular/core';
import { Observable, finalize, tap } from 'rxjs';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { AdminUser, CreateUserRequest, QueryError, UserRole } from './models';

/** Signals-based user administration store. */
@Injectable({ providedIn: 'root' })
export class UsersStore {
  private readonly api = inject(ApiService);

  readonly users = signal<AdminUser[]>([]);
  readonly loading = signal(false);
  readonly saving = signal(false);
  readonly error = signal<QueryError | null>(null);

  load(): void {
    this.loading.set(true);
    this.error.set(null);
    this.api.listUsers().subscribe({
      next: ({ users }) => {
        this.users.set(users);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
      },
    });
  }

  create(request: CreateUserRequest): Observable<AdminUser> {
    this.saving.set(true);
    this.error.set(null);
    return this.api.createUser(request).pipe(
      tap({
        next: (user) => this.users.update((users) => [...users, user]),
        error: (error: unknown) => this.error.set(toQueryError(error)),
      }),
      finalize(() => this.saving.set(false)),
    );
  }

  rename(id: number, name: string): Observable<AdminUser> {
    return this.mutate(this.api.updateUser(id, name));
  }

  remove(id: number): Observable<void> {
    this.saving.set(true);
    this.error.set(null);
    return this.api.deleteUser(id).pipe(
      tap({
        next: () => this.users.update((users) => users.filter((user) => user.id !== id)),
        error: (error: unknown) => this.error.set(toQueryError(error)),
      }),
      finalize(() => this.saving.set(false)),
    );
  }

  changePassword(id: number, password: string): Observable<void> {
    this.saving.set(true);
    this.error.set(null);
    return this.api.changeUserPassword(id, password).pipe(
      tap({ error: (error: unknown) => this.error.set(toQueryError(error)) }),
      finalize(() => this.saving.set(false)),
    );
  }

  changeRole(id: number, role: UserRole): Observable<AdminUser> {
    return this.mutate(this.api.changeUserRole(id, role));
  }

  setEnabled(id: number, enabled: boolean): Observable<AdminUser> {
    return this.mutate(this.api.setUserEnabled(id, enabled));
  }

  find(id: number | null): AdminUser | null {
    return this.users().find((user) => user.id === id) ?? null;
  }

  private mutate(request: Observable<AdminUser>): Observable<AdminUser> {
    this.saving.set(true);
    this.error.set(null);
    return request.pipe(
      tap({
        next: (user) =>
          this.users.update((users) =>
            users.map((candidate) => (candidate.id === user.id ? user : candidate)),
          ),
        error: (error: unknown) => this.error.set(toQueryError(error)),
      }),
      finalize(() => this.saving.set(false)),
    );
  }
}
