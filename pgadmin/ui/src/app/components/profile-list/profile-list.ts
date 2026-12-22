import { Component, computed, input, output } from '@angular/core';
import { ConnectionProfile } from '../../core/models';

@Component({
  selector: 'app-profile-list',
  templateUrl: './profile-list.html',
  styleUrl: './profile-list.css',
})
export class ProfileList {
  readonly servers = input.required<readonly ConnectionProfile[]>();
  readonly selectedId = input<number | null>(null);
  readonly selectServer = output<number>();

  protected readonly countLabel = computed(() => {
    const count = this.servers().length;
    return `${count} connection${count === 1 ? '' : 's'}`;
  });
}
