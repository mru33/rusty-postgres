import { Component, computed, inject, signal } from '@angular/core';
import { ProfileList } from '../../components/profile-list/profile-list';
import { ProfileForm } from '../../components/profile-form/profile-form';
import { ProfilesStore } from '../../core/profiles.store';
import { ConnectionProfile, ProfileDraft } from '../../core/models';
import { ToastService } from '../../core/toast.service';
import { apiErrorMessage } from '../../core/api-error';

@Component({
  selector: 'app-profiles',
  imports: [ProfileList, ProfileForm],
  templateUrl: './profiles.html',
  styleUrl: './profiles.css',
})
export class Profiles {
  protected readonly store = inject(ProfilesStore);
  private readonly toast = inject(ToastService);

  protected readonly editingId = signal<number | null>(null);
  protected readonly editingProfile = computed(() => this.store.find(this.editingId()));
  protected readonly pendingDelete = signal<ConnectionProfile | null>(null);
  protected readonly testedName = signal<string | null>(null);

  protected readonly errorMessage = computed(() => {
    const error = this.store.error();
    if (!error) {
      return null;
    }
    return error.sqlstate ? `${error.message} (SQLSTATE ${error.sqlstate})` : error.message;
  });

  constructor() {
    this.store.load();
  }

  protected save(draft: ProfileDraft): void {
    if (draft.id === null) {
      this.store.create(draft).subscribe({
        next: (created) => this.toast.show(`Connection "${created.name}" created`, 'success'),
        error: (error: unknown) => this.toast.show(apiErrorMessage(error), 'error'),
      });
      return;
    }

    this.store
      .update(draft.id, {
        name: draft.name,
        host: draft.host,
        port: draft.port,
        user: draft.user,
        database: draft.database,
        password: draft.password,
        read_only: draft.read_only,
      })
      .subscribe({
        next: (updated) => {
          this.editingId.set(null);
          this.toast.show(`Connection "${updated.name}" updated`, 'success');
        },
        error: (error: unknown) => this.toast.show(apiErrorMessage(error), 'error'),
      });
  }

  protected edit(id: number): void {
    this.editingId.set(id);
  }

  protected requestDelete(id: number): void {
    this.pendingDelete.set(this.store.find(id));
  }

  protected cancelDelete(): void {
    this.pendingDelete.set(null);
  }

  protected confirmDelete(): void {
    const profile = this.pendingDelete();
    if (!profile) {
      return;
    }
    this.store.delete(profile.id).subscribe({
      next: () => {
        if (this.editingId() === profile.id) {
          this.editingId.set(null);
        }
        this.pendingDelete.set(null);
        this.toast.show(`Connection "${profile.name}" deleted`, 'success');
      },
      error: (error: unknown) => {
        this.pendingDelete.set(null);
        this.toast.show(apiErrorMessage(error), 'error');
      },
    });
  }

  protected test(id: number): void {
    this.testedName.set(this.store.find(id)?.name ?? null);
    this.store.test(id).subscribe({
      next: (result) => {
        if (result.ok) {
          this.toast.show(
            `Connection OK${result.server_version ? `: ${result.server_version}` : ''}`,
            'success',
          );
        } else {
          this.toast.show(result.error ?? 'Connection test failed', 'error');
        }
      },
      error: (error: unknown) => this.toast.show(apiErrorMessage(error), 'error'),
    });
  }

  protected connect(id: number): void {
    this.store.connect(id);
    const profile = this.store.find(id);
    this.toast.show(`Connected to ${profile?.name ?? 'profile'}`, 'success');
  }

  protected disconnect(): void {
    this.store.disconnect();
    this.toast.show('Disconnected', 'info');
  }
}
