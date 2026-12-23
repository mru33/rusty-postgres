import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { ActivatedRouteSnapshot, Router, RouterStateSnapshot, UrlTree, provideRouter } from '@angular/router';
import { adminGuard } from './admin.guard';
import { AdminUser } from './models';
import { SessionService } from './session.service';

const USER: AdminUser = {
  id: 1,
  name: 'alice',
  role: 'viewer',
  enabled: true,
  created_at: 1,
};

describe('adminGuard', () => {
  let session: SessionService;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideRouter([]), provideHttpClient(), provideHttpClientTesting()],
    });
    session = TestBed.inject(SessionService);
  });

  it('redirects anonymous visitors to login', () => {
    expect(String(run())).toBe('/login');
  });

  it('redirects signed-in non-admins to the dashboard', () => {
    session.authenticated.set(true);
    session.applyUser(USER);
    const result = run();
    expect(result).toBeInstanceOf(UrlTree);
    expect(String(result)).toBe('/dashboard');
  });

  it('allows administrators', () => {
    session.authenticated.set(true);
    session.applyUser({ ...USER, role: 'admin' });
    expect(run()).toBe(true);
  });

  function run(): unknown {
    return TestBed.runInInjectionContext(() =>
      adminGuard({} as ActivatedRouteSnapshot, {} as RouterStateSnapshot),
    );
  }
});
