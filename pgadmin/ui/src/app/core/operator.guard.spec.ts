import { provideHttpClient } from '@angular/common/http';
import { provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { ActivatedRouteSnapshot, RouterStateSnapshot, UrlTree, provideRouter } from '@angular/router';
import { AdminUser } from './models';
import { operatorGuard } from './operator.guard';
import { SessionService } from './session.service';

const USER: AdminUser = {
  id: 2,
  name: 'olivia',
  role: 'viewer',
  enabled: true,
  created_at: 1,
};

describe('operatorGuard', () => {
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

  it('redirects viewers to the dashboard', () => {
    session.authenticated.set(true);
    session.applyUser(USER);
    const result = run();
    expect(result).toBeInstanceOf(UrlTree);
    expect(String(result)).toBe('/dashboard');
  });

  it('allows operators and admins', () => {
    session.authenticated.set(true);
    session.applyUser({ ...USER, role: 'operator' });
    expect(run()).toBe(true);

    session.applyUser({ ...USER, role: 'admin' });
    expect(run()).toBe(true);
  });

  function run(): unknown {
    return TestBed.runInInjectionContext(() =>
      operatorGuard({} as ActivatedRouteSnapshot, {} as RouterStateSnapshot),
    );
  }
});
