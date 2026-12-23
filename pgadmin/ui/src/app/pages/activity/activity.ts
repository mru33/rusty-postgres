import { Component, effect, inject, signal } from '@angular/core';
import { ConnectionPicker } from '../../components/connection-picker/connection-picker';
import { ActivityStore } from '../../core/activity.store';
import { ProfilesStore } from '../../core/profiles.store';
import { SettingsStore } from '../../core/settings.store';

@Component({
  selector: 'app-activity',
  imports: [ConnectionPicker],
  templateUrl: './activity.html',
  styleUrl: './activity.css',
})
export class Activity {
  protected readonly profiles = inject(ProfilesStore);
  protected readonly store = inject(ActivityStore);
  private readonly settings = inject(SettingsStore);

  protected readonly intervalSeconds = signal(this.settings.autoRefreshSeconds());

  constructor() {
    // Owns the polling timer; reruns when the profile or interval changes and
    // clears the old timer through onCleanup.
    effect((onCleanup) => {
      const profile = this.profiles.activeProfile();
      const seconds = this.intervalSeconds();
      if (!profile) {
        this.store.clear();
        return;
      }
      this.store.load(profile.id);
      const timer = setInterval(() => this.store.load(profile.id), seconds * 1000);
      onCleanup(() => clearInterval(timer));
    });
  }

  protected setIntervalSeconds(value: string): void {
    const seconds = Number.parseInt(value, 10);
    if (!Number.isNaN(seconds) && seconds > 0) {
      this.intervalSeconds.set(seconds);
    }
  }

  protected refresh(): void {
    const profile = this.profiles.activeProfile();
    if (profile) {
      this.store.load(profile.id);
    }
  }

  protected terminate(pid: number): void {
    const profile = this.profiles.activeProfile();
    if (!profile) {
      return;
    }
    if (window.confirm(`Terminate session ${pid}?`)) {
      this.store.terminate(profile.id, pid);
    }
  }

  protected duration(ms: number): string {
    if (ms < 1000) {
      return `${Math.round(ms)} ms`;
    }
    const seconds = ms / 1000;
    return seconds < 60 ? `${seconds.toFixed(1)} s` : `${Math.round(seconds / 60)} min`;
  }
}
