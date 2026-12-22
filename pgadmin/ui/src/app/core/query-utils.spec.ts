import { QueryResult } from './models';
import { toCsv, toJson, typeLabel } from './query-utils';

const RESULT: QueryResult = {
  columns: [
    { name: 'id', type_oid: 23 },
    { name: 'name', type_oid: 25 },
  ],
  rows: [
    ['1', 'plain'],
    ['2', 'a,b'],
    ['3', 'say "hi"'],
    ['4', null],
  ],
  command: 'SELECT 4',
  elapsed_ms: 7,
};

describe('query-utils', () => {
  it('exports CSV with a header, quoting and NULL as empty', () => {
    expect(toCsv(RESULT)).toBe(
      ['id,name', '1,plain', '2,"a,b"', '3,"say ""hi"""', '4,'].join('\n'),
    );
  });

  it('exports JSON rows keyed by column name', () => {
    const parsed = JSON.parse(toJson(RESULT)) as Record<string, string | null>[];
    expect(parsed.length).toBe(4);
    expect(parsed[1]).toEqual({ id: '2', name: 'a,b' });
    expect(parsed[3]['name']).toBeNull();
  });

  it('labels known and unknown type oids', () => {
    expect(typeLabel(23)).toBe('int4');
    expect(typeLabel(25)).toBe('text');
    expect(typeLabel(99999)).toBe('oid 99999');
  });
});
