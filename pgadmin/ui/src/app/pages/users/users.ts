import { Component, computed, effect, inject, signal } from '@angular/core';
import { Router } from '@angular/router';
import { AdminUser, UserRole } from '../../core/models';
import { SessionService } from '../../core/session.service';
import { UsersStore } from '../../core/users.store';
import { ToastService } from '../../core/toast.service';

const ROLES: UserRole[] = ['admin', 'operator', 'viewer'];

@Component({
  selector: 'app-users',
  templateUrl: './users.html',
  styleUrl: './users.css',
})
export class Users {
  protected readonly store = inject(UsersStore);
  protected readonly session = inject(SessionService);
  private readonly toast = inject(ToastService);
  private readonly router = inject(Router);

  protected readonly roles = ROLES;

  protected readonly selectedId = signal<number | null>(null);
  protected readonly selectedUser = computed(() => this.store.find(this.selectedId()));
  protected readonly pendingDelete = signal<AdminUser | null>(null);

  protected readonly createName = signal('');
  protected readonly createPassword = signal('');
  protected readonly createRole = signal<UserRole>('viewer');
  protected readonly createEnabled = signal(true);

  protected readonly editName = signal('');
  protected readonly editRole = signal<UserRole>('viewer');
  protected readonly newPassword = signal('');

  protected readonly canCreate = computed(
    () =>
      this.createName().trim().length > 0 &&
      this.createPassword().length > 0 &&
      !this.store.saving(),
  );

  protected readonly errorHint = computed(() => {
    const error = this.store.error();
    if (!error) {
      return null;
    }
    if (error.status === 409) {
      return 'The server protects the last enabled administrator: add or promote another admin first.';
    }
    if (/own account/i.test(error.message)) {
      return 'You cannot delete the account you are signed in with.';
    }
    return null;
  });

  constructor() {
    this.store.load();
    effect(() => {
      const user = this.selectedUser();
      this.editName.set(user?.name ?? '');
      this.editRole.set(user?.role ?? 'viewer');
      this.newPassword.set('');
    });
  }

  protected select(id: number): void {
    this.selectedId.set(id);
  }

  protected setCreateRole(value: string): void {
    this.createRole.set(asRole(value));
  }

  protected setEditRole(value: string): void {
    this.editRole.set(asRole(value));
  }

  protected create(event: Event): void {
    event.preventDefault();
    if (!this.canCreate()) {
      return;
    }
    this.store
      .create({
        name: this.createName().trim(),
        password: this.createPassword(),
        role: this.createRole(),
        enabled: this.createEnabled(),
      })
      .subscribe({
        next: (user) => {
          this.toast.show(`User "${user.name}" created`, 'success');
          this.createName.set('');
          this.createPassword.set('');
          this.createRole.set('viewer');
          this.createEnabled.set(true);
        },
        error: () => this.toast.show(this.errorMessage(), 'error'),
      });
  }

  protected saveName(): void {
    const user = this.selectedUser();
    const name = this.editName().trim();
    if (!user || name.length === 0 || name === user.name) {
      return;
    }
    this.store.rename(user.id, name).subscribe({
      next: (updated) => {
        this.toast.show(`User renamed to "${updated.name}"`, 'success');
        this.syncSession(updated);
      },
      error: () => this.toast.show(this.errorMessage(), 'error'),
    });
  }

  protected applyRole(): void {
    const user = this.selectedUser();
    if (!user || this.editRole() === user.role) {
      return;
    }
    this.store.changeRole(user.id, this.editRole()).subscribe({
      next: (updated) => {
        this.toast.show(`Role for "${updated.name}" is now ${updated.role}`, 'success');
        this.syncSession(updated);
      },
      error: () => this.toast.show(this.errorMessage(), 'error'),
    });
  }

  protected resetPassword(): void {
    const user = this.selectedUser();
    const password = this.newPassword();
    if (!user || password.length === 0) {
      return;
    }
    this.store.changePassword(user.id, password).subscribe({
      next: () => {
        this.newPassword.set('');
        this.toast.show(`Password reset for "${user.name}"`, 'success');
      },
      error: () => this.toast.show(this.errorMessage(), 'error'),
    });
  }

  protected toggleEnabled(): void {
    const user = this.selectedUser();
    if (!user) {
      return;
    }
    this.store.setEnabled(user.id, !user.enabled).subscribe({
      next: (updated) => {
        this.toast.show(
          `User "${updated.name}" ${updated.enabled ? 'enabled' : 'disabled'}`,
          'success',
        );
        this.syncSession(updated);
      },
      error: () => this.toast.show(this.errorMessage(), 'error'),
    });
  }

  protected requestDelete(user: AdminUser): void {
    this.pendingDelete.set(user);
  }

  protected cancelDelete(): void {
    this.pendingDelete.set(null);
  }

  protected confirmDelete(): void {
    const user = this.pendingDelete();
    if (!user) {
      return;
    }
    this.store.remove(user.id).subscribe({
      next: () => {
        this.pendingDelete.set(null);
        if (this.selectedId() === user.id) {
          this.selectedId.set(null);
        }
        this.toast.show(`User "${user.name}" deleted`, 'success');
      },
      error: () => this.toast.show(this.errorMessage(), 'error'),
    });
  }

  protected date(seconds: number): string {
    return new Date(seconds * 1000).toLocaleString();
  }

  private syncSession(user: AdminUser): void {
    if (user.id !== this.session.userId()) {
      return;
    }
    this.session.applyUser(user);
    if (!user.enabled) {
      this.session.clear();
      this.toast.show('Your account was disabled; you have been signed out.', 'error');
      void this.router.navigateByUrl('/login');
    } else if (user.role !== 'admin') {
      this.toast.show('Your role changed; leaving admin pages.', 'info');
      void this.router.navigateByUrl('/dashboard');
    }
  }

  private errorMessage(): string {
    const error = this.store.error();
    return error
      ? error.sqlstate
        ? `${error.message} (SQLSTATE ${error.sqlstate})`
        : error.message
      : 'Request failed';
  }
}

function asRole(value: string): UserRole {
  return value === 'admin' || value === 'operator' ? value : 'viewer';
}
