import { Component, computed, input, output } from '@angular/core';
import { ConnectionProfile } from '../../core/models';

@Component({
  selector: 'app-profile-list',
  templateUrl: './profile-list.html',
  styleUrl: './profile-list.css',
})
export class ProfileList {
  readonly servers = input.required<readonly ConnectionProfile[]>();
  readonly activeId = input<number | null>(null);
  readonly editingId = input<number | null>(null);
  readonly testingId = input<number | null>(null);

  readonly selectServer = output<number>();
  readonly connect = output<number>();
  readonly disconnect = output<void>();
  readonly edit = output<number>();
  readonly remove = output<number>();
  readonly test = output<number>();

  protected readonly countLabel = computed(() => {
    const count = this.servers().length;
    return `${count} connection${count === 1 ? '' : 's'}`;
  });
}
