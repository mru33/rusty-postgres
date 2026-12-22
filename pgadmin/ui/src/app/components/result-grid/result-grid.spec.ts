import { TestBed } from '@angular/core/testing';
import { QueryResult } from '../../core/models';
import { ResultGrid } from './result-grid';

function makeResult(count: number): QueryResult {
  return {
    columns: [
      { name: 'id', type_oid: 23 },
      { name: 'parity', type_oid: 25 },
    ],
    rows: Array.from({ length: count }, (_, index) => [
      String(index),
      index % 2 === 0 ? 'even' : 'odd',
    ]),
    command: `SELECT ${count}`,
    elapsed_ms: 12,
  };
}

function buttonByText(element: HTMLElement, text: string): HTMLButtonElement {
  const button = Array.from(element.querySelectorAll('button')).find((candidate) =>
    candidate.textContent?.includes(text),
  );
  if (!(button instanceof HTMLButtonElement)) {
    throw new Error(`button ${text} not found`);
  }
  return button;
}

describe('ResultGrid', () => {
  beforeEach(async () => {
    await TestBed.configureTestingModule({ imports: [ResultGrid] }).compileComponents();
  });

  it('caps rendered rows at one page', () => {
    const fixture = TestBed.createComponent(ResultGrid);
    fixture.componentRef.setInput('result', makeResult(60));
    fixture.detectChanges();

    const element = fixture.nativeElement as HTMLElement;
    expect(element.querySelectorAll('tbody tr').length).toBe(50);
    expect(element.textContent).toContain('Rows 1–50 of 60');

    buttonByText(element, 'Next').click();
    fixture.detectChanges();
    expect(element.querySelectorAll('tbody tr').length).toBe(10);
    expect(element.textContent).toContain('Rows 51–60 of 60');
  });

  it('filters rows through the signal-backed search box', () => {
    const fixture = TestBed.createComponent(ResultGrid);
    fixture.componentRef.setInput('result', makeResult(10));
    fixture.detectChanges();

    const element = fixture.nativeElement as HTMLElement;
    const input = element.querySelector('input[type="search"]') as HTMLInputElement;
    input.value = 'odd';
    input.dispatchEvent(new Event('input'));
    fixture.detectChanges();

    expect(element.querySelectorAll('tbody tr').length).toBe(5);
    expect(element.textContent).toContain('5 / 10 rows');
  });

  it('sorts by column and toggles direction', () => {
    const fixture = TestBed.createComponent(ResultGrid);
    fixture.componentRef.setInput('result', makeResult(10));
    fixture.detectChanges();

    const element = fixture.nativeElement as HTMLElement;
    const idHeader = element.querySelector('th .sort') as HTMLButtonElement;
    idHeader.click();
    fixture.detectChanges();
    expect(firstCell(element)).toBe('0');

    idHeader.click();
    fixture.detectChanges();
    expect(firstCell(element)).toBe('9');
  });
});

function firstCell(element: HTMLElement): string {
  return element.querySelector('tbody tr td')?.textContent?.trim() ?? '';
}
