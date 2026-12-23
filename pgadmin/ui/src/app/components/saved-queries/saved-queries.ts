import { Component, inject, input, output, signal } from '@angular/core';
import { SavedQueriesStore, SavedQuery } from '../../core/saved-queries.store';

@Component({
  selector: 'app-saved-queries',
  templateUrl: './saved-queries.html',
  styleUrl: './saved-queries.css',
})
export class SavedQueries {
  protected readonly store = inject(SavedQueriesStore);

  readonly sql = input.required<string>();
  readonly open = output<string>();

  protected readonly editingId = signal<string | null>(null);
  protected readonly draftName = signal('');

  protected save(nameInput: HTMLInputElement): void {
    const saved = this.store.save(nameInput.value, this.sql());
    if (saved) {
      nameInput.value = '';
    }
  }

  protected startRename(query: SavedQuery): void {
    this.editingId.set(query.id);
    this.draftName.set(query.name);
  }

  protected commitRename(): void {
    const id = this.editingId();
    if (id) {
      this.store.rename(id, this.draftName());
    }
    this.editingId.set(null);
  }
}
