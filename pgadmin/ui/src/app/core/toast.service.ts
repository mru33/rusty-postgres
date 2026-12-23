import { Injectable, signal } from '@angular/core';

export type ToastKind = 'info' | 'success' | 'error';

export interface Toast {
  id: number;
  message: string;
  kind: ToastKind;
}

/** Tiny signals-based notification service used by pages and stores' callers. */
@Injectable({ providedIn: 'root' })
export class ToastService {
  private counter = 1;
  readonly toasts = signal<Toast[]>([]);
  /** Auto-dismiss timers, kept in a signal so they can be inspected and cleared. */
  private readonly timers = signal<ReadonlyMap<number, ReturnType<typeof setTimeout>>>(
    new Map(),
  );

  show(message: string, kind: ToastKind = 'info', ttlMs = 4000): number {
    const id = this.counter++;
    this.toasts.update((toasts) => [...toasts, { id, message, kind }]);
    if (ttlMs > 0) {
      const timer = setTimeout(() => this.dismiss(id), ttlMs);
      this.timers.update((timers) => new Map(timers).set(id, timer));
    }
    return id;
  }

  dismiss(id: number): void {
    const timer = this.timers().get(id);
    if (timer !== undefined) {
      clearTimeout(timer);
    }
    this.timers.update((timers) => {
      const next = new Map(timers);
      next.delete(id);
      return next;
    });
    this.toasts.update((toasts) => toasts.filter((toast) => toast.id !== id));
  }

  clear(): void {
    for (const timer of this.timers().values()) {
      clearTimeout(timer);
    }
    this.timers.set(new Map());
    this.toasts.set([]);
  }
}
