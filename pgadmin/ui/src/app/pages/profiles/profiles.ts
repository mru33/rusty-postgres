import { Component, computed, inject, signal } from '@angular/core';
import { ProfileList } from '../../components/profile-list/profile-list';
import { ProfileForm } from '../../components/profile-form/profile-form';
import { ProfilesStore } from '../../core/profiles.store';
import { ProfileDraft } from '../../core/models';
import { ToastService } from '../../core/toast.service';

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
      this.store.create(draft);
      return;
    }

    this.store.updateLocal(draft.id, {
      name: draft.name,
      host: draft.host,
      port: draft.port,
      user: draft.user,
      database: draft.database,
      read_only: draft.read_only,
    });
    this.editingId.set(null);
    this.toast.show('Connection updated for this session', 'success');
  }

  protected edit(id: number): void {
    this.editingId.set(id);
  }

  protected remove(id: number): void {
    this.store.deleteLocal(id);
    if (this.editingId() === id) {
      this.editingId.set(null);
    }
    this.toast.show('Connection removed for this session', 'info');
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
