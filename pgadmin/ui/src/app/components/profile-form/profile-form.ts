import { Component, computed, effect, input, output, signal } from '@angular/core';
import { ConnectionProfile, ProfileDraft } from '../../core/models';

@Component({
  selector: 'app-profile-form',
  templateUrl: './profile-form.html',
  styleUrl: './profile-form.css',
})
export class ProfileForm {
  readonly editing = input<ConnectionProfile | null>(null);
  readonly saving = input(false);
  readonly error = input<string | null>(null);
  readonly save = output<ProfileDraft>();

  protected readonly name = signal('');
  protected readonly host = signal('127.0.0.1');
  protected readonly port = signal(5432);
  protected readonly user = signal('postgres');
  protected readonly database = signal('postgres');
  protected readonly password = signal('');
  protected readonly clearPassword = signal(false);
  protected readonly readOnly = signal(true);

  protected readonly isEditing = computed(() => this.editing() !== null);
  protected readonly hasStoredPassword = computed(
    () => this.editing()?.has_password === true,
  );

  protected readonly canSave = computed(
    () =>
      this.name().trim().length > 0 &&
      this.host().trim().length > 0 &&
      this.user().trim().length > 0 &&
      this.database().trim().length > 0 &&
      this.port() >= 1 &&
      this.port() <= 65535 &&
      !this.saving(),
  );

  constructor() {
    effect(() => {
      const profile = this.editing();
      this.password.set('');
      this.clearPassword.set(false);
      if (profile) {
        this.name.set(profile.name);
        this.host.set(profile.host);
        this.port.set(profile.port);
        this.user.set(profile.user);
        this.database.set(profile.database);
        this.readOnly.set(profile.read_only);
      } else {
        this.name.set('');
        this.host.set('127.0.0.1');
        this.port.set(5432);
        this.user.set('postgres');
        this.database.set('postgres');
        this.readOnly.set(true);
      }
    });
  }

  protected setPort(value: string): void {
    const port = Number.parseInt(value, 10);
    this.port.set(Number.isNaN(port) ? 0 : port);
  }

  protected submit(event: Event): void {
    event.preventDefault();
    if (!this.canSave()) {
      return;
    }
    this.save.emit({
      id: this.editing()?.id ?? null,
      name: this.name().trim(),
      host: this.host().trim(),
      port: this.port(),
      user: this.user().trim(),
      database: this.database().trim(),
      // Omitting the password keeps the stored one; '' clears it.
      password: this.isEditing()
        ? this.clearPassword()
          ? ''
          : this.password() || undefined
        : this.password() || undefined,
      read_only: this.readOnly(),
    });
  }
}
