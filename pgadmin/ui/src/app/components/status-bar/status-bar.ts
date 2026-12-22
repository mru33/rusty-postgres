import { Component, computed, effect, inject, signal } from '@angular/core';
import { ApiService } from '../../core/api.service';
import { apiErrorMessage } from '../../core/api-error';
import { Status } from '../../core/models';

@Component({
  selector: 'app-status-bar',
  templateUrl: './status-bar.html',
  styleUrl: './status-bar.css',
})
export class StatusBar {
  private readonly api = inject(ApiService);

  protected readonly status = signal<Status | null>(null);
  protected readonly error = signal<string | null>(null);

  protected readonly databaseState = computed(() => {
    if (this.error()) {
      return 'API unreachable';
    }
    const status = this.status();
    if (!status) {
      return 'connecting…';
    }
    return status.database_connected ? 'database connected' : 'database offline';
  });

  protected readonly healthy = computed(
    () => this.status() !== null && this.error() === null && this.status()?.database_connected === true,
  );

  constructor() {
    // Poll the status endpoint every 15 seconds; the effect owns the timer.
    effect((onCleanup) => {
      const refresh = (): void => {
        this.api.status().subscribe({
          next: (status) => {
            this.status.set(status);
            this.error.set(null);
          },
          error: (error: unknown) => this.error.set(apiErrorMessage(error)),
        });
      };

      refresh();
      const timer = setInterval(refresh, 15_000);
      onCleanup(() => clearInterval(timer));
    });
  }
}
