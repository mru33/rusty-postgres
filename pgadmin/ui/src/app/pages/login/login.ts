import { Component, computed, effect, inject, signal } from '@angular/core';
import { Router } from '@angular/router';
import { SessionService } from '../../core/session.service';

@Component({
  selector: 'app-login',
  templateUrl: './login.html',
  styleUrl: './login.css',
})
export class Login {
  protected readonly session = inject(SessionService);
  private readonly router = inject(Router);

  protected readonly username = signal('');
  protected readonly password = signal('');

  protected readonly canSubmit = computed(
    () =>
      this.username().trim().length > 0 &&
      this.password().length > 0 &&
      !this.session.busy(),
  );

  constructor() {
    // Navigate as soon as the session signal flips after a successful login.
    effect(() => {
      if (this.session.authenticated()) {
        void this.router.navigateByUrl('/workbench');
      }
    });
  }

  protected submit(event: Event): void {
    event.preventDefault();
    if (!this.canSubmit()) {
      return;
    }
    this.session.login({
      username: this.username().trim(),
      password: this.password(),
    });
  }
}
