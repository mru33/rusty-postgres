import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { JobsStore } from './jobs.store';
import { Job } from './models';

const JOB: Job = {
  id: 'job-1',
  kind: 'backup',
  user_id: 1,
  profile_id: 2,
  status: 'running',
  bytes: 25,
  total_bytes: 100,
  percent: 25,
  error: null,
  sqlstate: null,
  created_at: 10,
  updated_at: 11,
};

describe('JobsStore', () => {
  let store: JobsStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(JobsStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('refreshes the job list on each load', () => {
    store.load();
    http.expectOne('/api/jobs').flush({ jobs: [JOB] });
    expect(store.jobs()[0].status).toBe('running');
    expect(store.activeCount()).toBe(1);

    store.load();
    http.expectOne('/api/jobs').flush({ jobs: [{ ...JOB, status: 'done', percent: 100 }] });
    expect(store.jobs()[0].status).toBe('done');
    expect(store.activeCount()).toBe(0);
    expect(store.lastUpdated()).not.toBeNull();
  });

  it('cancels a job from the server response without optimistic updates', () => {
    store.jobs.set([JOB]);
    store.cancel('job-1');

    const request = http.expectOne('/api/jobs/job-1/cancel');
    expect(request.request.method).toBe('POST');
    expect(store.jobs()[0].status).toBe('running');

    request.flush({ ...JOB, status: 'cancelled', percent: 25 });
    expect(store.jobs()[0].status).toBe('cancelled');
  });

  it('loads a job into the detail drawer', () => {
    store.openDetail('job-1');
    expect(store.selectedId()).toBe('job-1');
    http.expectOne('/api/jobs/job-1').flush(JOB);

    expect(store.detail()?.id).toBe('job-1');
    store.closeDetail();
    expect(store.detail()).toBeNull();
  });
});
