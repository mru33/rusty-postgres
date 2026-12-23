import { Component, inject, output, signal } from '@angular/core';
import { CatalogStore } from '../../core/catalog.store';
import { CatalogNode, CatalogNodeKind } from '../../core/models';

@Component({
  selector: 'app-object-browser',
  templateUrl: './object-browser.html',
  styleUrl: './object-browser.css',
  host: { '(document:keydown.escape)': 'closeMenu()' },
})
export class ObjectBrowser {
  protected readonly store = inject(CatalogStore);

  readonly queryTable = output<CatalogNode>();

  protected readonly menuNode = signal<CatalogNode | null>(null);
  protected readonly menuPosition = signal({ x: 0, y: 0 });

  protected icon(kind: CatalogNodeKind): string {
    switch (kind) {
      case 'database':
        return 'DB';
      case 'schema':
        return 'S';
      case 'table':
        return 'T';
      case 'view':
        return 'V';
      case 'function':
        return 'ƒ';
    }
  }

  protected openContextMenu(event: MouseEvent, node: CatalogNode): void {
    if (node.kind !== 'table' && node.kind !== 'view') {
      return;
    }
    event.preventDefault();
    this.menuNode.set(node);
    this.menuPosition.set({ x: event.clientX, y: event.clientY });
  }

  protected openMenuAt(event: MouseEvent, node: CatalogNode): void {
    event.stopPropagation();
    const rect = (event.currentTarget as HTMLElement).getBoundingClientRect();
    this.menuNode.set(node);
    this.menuPosition.set({ x: rect.left, y: rect.bottom + 4 });
  }

  protected closeMenu(): void {
    this.menuNode.set(null);
  }
}
