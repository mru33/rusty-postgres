import { ErdRelation, TableSeed, deriveRelations, deriveTables, layoutTables } from './erd.store';

const COLUMN_ROWS = [
  ['public', 'users', 'id', 'integer'],
  ['public', 'users', 'name', 'text'],
  ['public', 'orders', 'id', 'integer'],
  ['public', 'orders', 'user_id', 'integer'],
  ['public', 'orders', 'user_id', 'integer'],
];

const FK_ROWS = [
  ['orders_user_id_fkey', 'public', 'orders', 'public', 'users', 'user_id', 'id'],
  ['ghost_fk', 'public', 'orders', 'public', 'missing', 'user_id', 'id'],
];

describe('ERD graph', () => {
  it('derives unique tables, columns and valid foreign keys', () => {
    const tables = deriveTables(COLUMN_ROWS);
    expect(tables.map((table) => table.id)).toEqual(['public.orders', 'public.users']);
    expect(tables[0].columns.map((column) => column.name)).toEqual(['id', 'user_id']);
    expect(tables[1].columns.length).toBe(2);

    const relations = deriveRelations(FK_ROWS, tables);
    expect(relations.length).toBe(1);
    expect(relations[0]).toMatchObject({
      sourceId: 'public.orders',
      targetId: 'public.users',
      sourceColumn: 'user_id',
      targetColumn: 'id',
    });
  });

  it('lays out nodes deterministically regardless of input order', () => {
    const tables: TableSeed[] = deriveTables(COLUMN_ROWS);
    const relations: ErdRelation[] = deriveRelations(FK_ROWS, tables);

    const first = layoutTables(tables, relations);
    const second = layoutTables([...tables].reverse(), [...relations].reverse());

    expect(second).toEqual(first);
    expect(first.every((table) => Number.isFinite(table.x) && Number.isFinite(table.y))).toBe(true);
    expect(first.every((table) => table.height > 30)).toBe(true);
    expect(new Set(first.map((table) => `${table.x},${table.y}`)).size).toBe(first.length);
  });
});
