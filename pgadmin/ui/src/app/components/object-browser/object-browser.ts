import { Component, inject } from '@angular/core';
import { CatalogStore } from '../../core/catalog.store';
import { CatalogNodeKind } from '../../core/models';

@Component({
  selector: 'app-object-browser',
  templateUrl: './object-browser.html',
  styleUrl: './object-browser.css',
})
export class ObjectBrowser {
  protected readonly store = inject(CatalogStore);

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
}
