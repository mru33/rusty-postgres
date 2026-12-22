import { Component, input, output } from '@angular/core';
import { QueryHistoryEntry } from '../../core/models';

@Component({
  selector: 'app-query-history',
  templateUrl: './query-history.html',
  styleUrl: './query-history.css',
})
export class QueryHistory {
  readonly entries = input.required<readonly QueryHistoryEntry[]>();
  readonly reuse = output<QueryHistoryEntry>();
  readonly clear = output<void>();

  protected time(at: number): string {
    return new Date(at).toLocaleTimeString();
  }
}
