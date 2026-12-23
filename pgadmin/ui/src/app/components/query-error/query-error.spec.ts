import { TestBed } from '@angular/core/testing';
import { QueryErrorPanel } from './query-error';

describe('QueryErrorPanel', () => {
  beforeEach(async () => {
    await TestBed.configureTestingModule({ imports: [QueryErrorPanel] }).compileComponents();
  });

  it('renders nothing without an error', () => {
    const fixture = TestBed.createComponent(QueryErrorPanel);
    fixture.detectChanges();
    expect(fixture.nativeElement.querySelector('.error-panel')).toBeNull();
  });

  it('renders the message, SQLSTATE and HTTP status', () => {
    const fixture = TestBed.createComponent(QueryErrorPanel);
    fixture.componentRef.setInput('error', {
      message: 'syntax error at or near "SELEC"',
      status: 400,
      sqlstate: '42601',
    });
    fixture.detectChanges();

    const text = (fixture.nativeElement as HTMLElement).textContent ?? '';
    expect(text).toContain('Query failed');
    expect(text).toContain('SQLSTATE 42601');
    expect(text).toContain('HTTP 400');
    expect(text).toContain('syntax error');
  });

  it('renders SQLSTATE 57014 distinctly as a cancellation', () => {
    const fixture = TestBed.createComponent(QueryErrorPanel);
    fixture.componentRef.setInput('error', {
      message: 'canceling statement due to user request',
      status: 400,
      sqlstate: '57014',
    });
    fixture.detectChanges();

    const element = fixture.nativeElement as HTMLElement;
    const panel = element.querySelector('.error-panel');
    expect(panel?.classList.contains('cancelled')).toBe(true);
    expect(element.textContent).toContain('Query cancelled');
    expect(element.textContent).toContain('SQLSTATE 57014');
    expect(element.textContent).not.toContain('Query failed');
  });
});
