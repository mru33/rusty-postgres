import { Component, inject, input, output } from '@angular/core';
import { QueryContext } from '../../core/models';
import { SettingsStore } from '../../core/settings.store';

@Component({
  selector: 'app-sql-editor',
  templateUrl: './sql-editor.html',
  styleUrl: './sql-editor.css',
})
export class SqlEditor {
  protected readonly settings = inject(SettingsStore);

  readonly sql = input.required<string>();
  readonly running = input(false);
  readonly cancelling = input(false);
  readonly canRun = input(false);
  readonly context = input<QueryContext | null>(null);

  readonly sqlChange = output<string>();
  readonly run = output<void>();
  readonly cancel = output<void>();

  protected onInput(event: Event): void {
    this.sqlChange.emit((event.target as HTMLTextAreaElement).value);
  }

  protected onKeydown(event: KeyboardEvent): void {
    if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
      event.preventDefault();
      this.trigger();
    }
  }

  protected trigger(): void {
    if (this.canRun() && !this.running()) {
      this.run.emit();
    }
  }
}
