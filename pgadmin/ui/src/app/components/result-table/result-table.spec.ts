import { TestBed } from '@angular/core/testing';
import { QueryResult } from '../../core/models';
import { ResultTable } from './result-table';

describe('ResultTable', () => {
  beforeEach(async () => {
    await TestBed.configureTestingModule({ imports: [ResultTable] }).compileComponents();
  });

  it('shows a placeholder before a query runs', () => {
    const fixture = TestBed.createComponent(ResultTable);
    fixture.detectChanges();

    const element = fixture.nativeElement as HTMLElement;
    expect(element.querySelector('table')).toBeNull();
    expect(element.textContent).toContain('Run a query');
  });

  it('renders columns, rows and metadata from the result signal', () => {
    const fixture = TestBed.createComponent(ResultTable);
    const result: QueryResult = {
      columns: [
        { name: 'id', type_oid: 23 },
        { name: 'name', type_oid: 25 },
      ],
      rows: [
        ['1', 'alice'],
        ['2', null],
      ],
      command: 'SELECT 2',
      elapsed_ms: 4,
    };
    fixture.componentRef.setInput('result', result);
    fixture.detectChanges();

    const element = fixture.nativeElement as HTMLElement;
    const headers = Array.from(element.querySelectorAll('th')).map((th) =>
      th.textContent?.trim(),
    );

    expect(headers).toEqual(['id', 'name']);
    expect(element.querySelectorAll('tbody tr').length).toBe(2);
    expect(element.textContent).toContain('SELECT 2');
    expect(element.textContent).toContain('4 ms');
    expect(element.textContent).toContain('NULL');
  });
});
