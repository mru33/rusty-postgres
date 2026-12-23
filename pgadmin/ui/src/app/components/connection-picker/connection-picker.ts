import { Component, inject, input } from '@angular/core';
import { ProfilesStore } from '../../core/profiles.store';

/** Shared profile selector for tool pages. */
@Component({
  selector: 'app-connection-picker',
  templateUrl: './connection-picker.html',
  styleUrl: './connection-picker.css',
})
export class ConnectionPicker {
  protected readonly store = inject(ProfilesStore);
  readonly label = input('Connection');

  constructor() {
    if (this.store.servers().length === 0 && !this.store.loading()) {
      this.store.load();
    }
  }

  protected connect(value: string): void {
    if (value === '') {
      this.store.disconnect();
      return;
    }
    const id = Number.parseInt(value, 10);
    if (!Number.isNaN(id)) {
      this.store.connect(id);
    }
  }
}
