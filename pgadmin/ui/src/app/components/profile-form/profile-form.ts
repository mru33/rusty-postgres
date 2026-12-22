import { Component, computed, input, output, signal } from '@angular/core';
import { NewProfile } from '../../core/models';

@Component({
  selector: 'app-profile-form',
  templateUrl: './profile-form.html',
  styleUrl: './profile-form.css',
})
export class ProfileForm {
  readonly saving = input(false);
  readonly error = input<string | null>(null);
  readonly create = output<NewProfile>();

  protected readonly name = signal('');
  protected readonly host = signal('127.0.0.1');
  protected readonly port = signal(5432);
  protected readonly user = signal('postgres');
  protected readonly database = signal('postgres');
  protected readonly password = signal('');
  protected readonly readOnly = signal(true);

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

  protected setPort(value: string): void {
    const port = Number.parseInt(value, 10);
    this.port.set(Number.isNaN(port) ? 0 : port);
  }

  protected submit(event: Event): void {
    event.preventDefault();
    if (!this.canSave()) {
      return;
    }
    this.create.emit({
      name: this.name().trim(),
      host: this.host().trim(),
      port: this.port(),
      user: this.user().trim(),
      database: this.database().trim(),
      password: this.password() || undefined,
      read_only: this.readOnly(),
    });
  }
}
