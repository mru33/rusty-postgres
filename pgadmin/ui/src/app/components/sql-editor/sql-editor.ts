import { Component, computed, input, model, output } from '@angular/core';
import { ConnectionProfile } from '../../core/models';

@Component({
  selector: 'app-sql-editor',
  templateUrl: './sql-editor.html',
  styleUrl: './sql-editor.css',
})
export class SqlEditor {
  readonly sql = model.required<string>();
  readonly server = input<ConnectionProfile | null>(null);
  readonly running = input(false);
  readonly run = output<void>();

  protected readonly canRun = computed(
    () => this.server() !== null && this.sql().trim().length > 0 && !this.running(),
  );

  protected onKeydown(event: KeyboardEvent): void {
    if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
      event.preventDefault();
      this.trigger();
    }
  }

  protected trigger(): void {
    if (this.canRun()) {
      this.run.emit();
    }
  }
}
