import { HttpEventType, HttpHeaders, provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import {
  BackupStore,
  buildBackupRequest,
  parseBackupFilename,
} from './backup.store';
import { ConnectionProfile } from './models';

const PROFILE: ConnectionProfile = {
  id: 1,
  name: 'Local dev',
  host: '127.0.0.1',
  port: 5432,
  user: 'postgres',
  database: 'app',
  has_password: false,
  read_only: false,
};

describe('BackupStore', () => {
  let store: BackupStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(BackupStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('builds a normalized backup request', () => {
    expect(
      buildBackupRequest({
        format: 'tar',
        schemaOnly: true,
        dataOnly: true,
        tables: [' public.users ', '', 'public.orders'],
      }),
    ).toEqual({
      format: 'tar',
      schema_only: true,
      data_only: false,
      tables: ['public.users', 'public.orders'],
    });
  });

  it('parses the download filename from Content-Disposition', () => {
    expect(parseBackupFilename('attachment; filename="backup-app-1.dump"')).toBe(
      'backup-app-1.dump',
    );
    expect(parseBackupFilename(null)).toBeNull();
  });

  it('streams progress and stores the downloaded blob', () => {
    store.backup(PROFILE, {
      format: 'custom',
      schemaOnly: false,
      dataOnly: true,
      tables: ['public.users'],
    });

    const request = http.expectOne('/api/servers/1/backup');
    expect(request.request.method).toBe('POST');
    expect(request.request.withCredentials).toBe(true);
    expect(request.request.body).toEqual({
      format: 'custom',
      schema_only: false,
      data_only: true,
      tables: ['public.users'],
    });

    request.event({ type: HttpEventType.DownloadProgress, loaded: 5, total: 10 });
    expect(store.bytes()).toBe(5);
    expect(store.totalBytes()).toBe(10);
    expect(store.percent()).toBe(50);

    const blob = new Blob(['0123456789']);
    request.flush(blob, {
      headers: new HttpHeaders({
        'Content-Disposition': 'attachment; filename="backup-local-1.dump"',
      }),
    });

    expect(store.blob()).toBe(blob);
    expect(store.filename()).toBe('backup-local-1.dump');
    expect(store.bytes()).toBe(10);
    expect(store.percent()).toBe(100);
    expect(store.done()).toBe(true);
    expect(store.running()).toBe(false);
  });

  it('extracts SQLSTATE from a blob error body', async () => {
    store.backup(PROFILE, {
      format: 'plain',
      schemaOnly: false,
      dataOnly: false,
      tables: [],
    });

    http.expectOne('/api/servers/1/backup').flush(
      new Blob([JSON.stringify({ error: 'permission denied', status: 403, sqlstate: '42501' })]),
      { status: 403, statusText: 'Forbidden' },
    );
    await new Promise((resolve) => setTimeout(resolve));

    expect(store.running()).toBe(false);
    expect(store.error()?.message).toBe('permission denied');
    expect(store.error()?.sqlstate).toBe('42501');
  });
});
