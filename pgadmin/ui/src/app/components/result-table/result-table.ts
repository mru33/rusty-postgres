import { Component, computed, input } from '@angular/core';
import { Cell, QueryResult } from '../../core/models';

@Component({
  selector: 'app-result-table',
  templateUrl: './result-table.html',
  styleUrl: './result-table.css',
})
export class ResultTable {
  readonly result = input<QueryResult | null>(null);

  protected readonly columns = computed(() => this.result()?.columns ?? []);
  protected readonly rows = computed(() => this.result()?.rows ?? []);
  protected readonly rowCount = computed(() => this.rows().length);

  protected display(cell: Cell): string {
    return cell ?? 'NULL';
  }
}
