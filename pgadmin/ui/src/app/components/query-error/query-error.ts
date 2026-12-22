import { Component, input } from '@angular/core';
import { QueryError } from '../../core/models';

@Component({
  selector: 'app-query-error',
  templateUrl: './query-error.html',
  styleUrl: './query-error.css',
})
export class QueryErrorPanel {
  readonly error = input<QueryError | null>(null);
}
