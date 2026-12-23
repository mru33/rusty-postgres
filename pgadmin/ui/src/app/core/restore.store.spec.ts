import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { Job } from './models';
import { MAX_UPLOAD_BYTES, RestoreStore } from './restore.store';

const JOB: Job = {
  id: 'job-1',
  kind: 'restore',
  user_id: 1,
  profile_id: 1,
  status: 'queued',
  bytes: 0,
  total_bytes: null,
  percent: null,
  error: null,
  sqlstate: null,
  created_at: 1,
  updated_at: 1,
};

describe('RestoreStore', () => {
  let store: RestoreStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(RestoreStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('previews an archive, then uploads it and refreshes the job', () => {
    const file = new File(['abc'], 'dump.tar', { type: 'application/x-tar' });
    store.setFile(file);
    expect(store.archiveName()).toBe('dump.tar');
    expect(store.archiveBytes()).toBe(3);

    store.previewArchive(1);
    const preview = http.expectOne('/api/servers/1/restore/preview');
    expect(preview.request.method).toBe('POST');
    expect(preview.request.body).toBe(file);
    expect(preview.request.withCredentials).toBe(true);
    expect(preview.request.headers.get('Content-Type')).toBe('application/octet-stream');
    preview.flush({ format: 'tar', objects: ['TABLE public.users', 'INDEX public.users_pkey'] });

    expect(store.preview()?.format).toBe('tar');
    expect(store.selectedCount()).toBe(2);
    store.toggleObject('TABLE public.users');
    expect(store.selectedCount()).toBe(1);

    store.startRestore(1, true);
    const restore = http.expectOne('/api/servers/1/restore?single_transaction=1');
    expect(restore.request.method).toBe('POST');
    expect(restore.request.body).toBe(file);
    expect(restore.request.headers.get('Content-Type')).toBe('application/octet-stream');
    restore.flush({ job: JOB });

    expect(store.jobId()).toBe('job-1');
    expect(store.jobPercent()).toBe(0);

    store.refreshJob();
    http
      .expectOne('/api/jobs/job-1')
      .flush({ ...JOB, status: 'running', bytes: 55, total_bytes: 100, percent: 55 });
    expect(store.job()?.status).toBe('running');
    expect(store.jobPercent()).toBe(55);

    store.cancelJob();
    const cancel = http.expectOne('/api/jobs/job-1/cancel');
    expect(cancel.request.method).toBe('POST');
    cancel.flush({ ...JOB, status: 'cancelled' });
    expect(store.job()?.status).toBe('cancelled');
    expect(store.jobFinished()).toBe(true);
  });

  it('refuses oversized archives before making a request', () => {
    store.setFile(new File(['abc'], 'dump.tar'));
    store.archiveBytes.set(MAX_UPLOAD_BYTES + 1);

    expect(store.overLimit()).toBe(true);
    store.previewArchive(1);
    http.expectNone('/api/servers/1/restore/preview');
    expect(store.error()?.message).toContain('512 MiB');
  });
});
