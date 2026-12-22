import { QueryResult } from './models';

const TYPE_LABELS: Readonly<Record<number, string>> = {
  16: 'bool',
  17: 'bytea',
  18: 'char',
  19: 'name',
  20: 'int8',
  21: 'int2',
  23: 'int4',
  25: 'text',
  26: 'oid',
  114: 'json',
  700: 'float4',
  701: 'float8',
  1042: 'bpchar',
  1043: 'varchar',
  1082: 'date',
  1083: 'time',
  1114: 'timestamp',
  1184: 'timestamptz',
  1700: 'numeric',
  2950: 'uuid',
  3802: 'jsonb',
};

export function typeLabel(typeOid: number): string {
  return TYPE_LABELS[typeOid] ?? `oid ${typeOid}`;
}

/** RFC 4180-style CSV with a header row; SQL NULL becomes an empty field. */
export function toCsv(result: QueryResult): string {
  const lines = [result.columns.map((column) => csvField(column.name)).join(',')];
  for (const row of result.rows) {
    lines.push(
      row
        .map((cell) => (cell === null ? '' : csvField(cell)))
        .join(','),
    );
  }
  return lines.join('\n');
}

/** JSON array of row objects keyed by column name. */
export function toJson(result: QueryResult): string {
  const keys = uniqueKeys(result.columns.map((column) => column.name));
  const records = result.rows.map((row) => {
    const record: Record<string, string | null> = {};
    row.forEach((cell, index) => {
      const key = keys[index] ?? `column_${index + 1}`;
      record[key] = cell;
    });
    return record;
  });
  return JSON.stringify(records, null, 2);
}

function csvField(value: string): string {
  return /[",\n\r]/.test(value) ? `"${value.replace(/"/g, '""')}"` : value;
}

function uniqueKeys(names: string[]): string[] {
  const seen = new Map<string, number>();
  return names.map((name, index) => {
    const base = name || `column_${index + 1}`;
    const count = (seen.get(base) ?? 0) + 1;
    seen.set(base, count);
    return count === 1 ? base : `${base}_${count}`;
  });
}
