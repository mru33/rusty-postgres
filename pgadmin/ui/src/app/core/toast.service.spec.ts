import { TestBed } from '@angular/core/testing';
import { vi } from 'vitest';
import { ToastService } from './toast.service';

describe('ToastService', () => {
  let service: ToastService;

  beforeEach(() => {
    TestBed.configureTestingModule({});
    service = TestBed.inject(ToastService);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('shows and dismisses notifications', () => {
    const id = service.show('Saved', 'success', 0);
    expect(service.toasts().length).toBe(1);
    expect(service.toasts()[0].message).toBe('Saved');

    service.dismiss(id);
    expect(service.toasts().length).toBe(0);
  });

  it('auto-dismisses after the TTL', () => {
    vi.useFakeTimers();
    service.show('Gone soon', 'info', 1000);
    expect(service.toasts().length).toBe(1);

    vi.advanceTimersByTime(1000);
    expect(service.toasts().length).toBe(0);
  });
});
